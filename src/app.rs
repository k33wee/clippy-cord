mod style;

use self::style as button;
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use cosmic::{
    Application, Element,
    app::ApplicationExt,
    iced::{self, Alignment, Length, Subscription, window},
    widget::{self, container, text},
};
use futures_util::SinkExt;

use crate::{
    audio,
    encoder::Encoder,
    geometry::{Crop, Selection},
    media,
    portal::{self, Mode},
    region,
};

type Task = cosmic::app::Task<Message>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Starting,
    Recording,
    Pausing,
    Paused,
    Resuming,
    Stopping,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "Ready to record",
            Self::Starting => "Starting recording...",
            Self::Recording => "Recording",
            Self::Pausing => "Pausing...",
            Self::Paused => "Recording paused",
            Self::Resuming => "Resuming...",
            Self::Stopping => "Finishing your recording...",
        }
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    TogglePopup,
    Close(window::Id),
    Surface(cosmic::surface::Action<Message>),
    Mode(Mode),
    SelectTarget,
    TargetReady(Result<Option<(Arc<media::Source>, media::Snapshot)>, String>),
    RegionSelected(Selection),
    ConfirmRegion,
    CancelRegion,
    ChooseFile,
    FileChosen(Result<Option<PathBuf>, String>),
    RefreshAudio,
    AudioLoaded(Result<Vec<audio::Source>, String>),
    AudioToggled(String, bool),
    Controller(media::Controller),
    Backend(media::Event),
    Start,
    Pause,
    Resume,
    Stop,
    Tick,
    DismissError,
}

pub struct Applet {
    core: cosmic::Core,
    standalone: bool,
    popup: Option<window::Id>,
    picker: Option<window::Id>,
    mode: Mode,
    source: Option<Arc<media::Source>>,
    snapshot: Option<media::Snapshot>,
    image: Option<iced::widget::image::Handle>,
    selection: Option<Selection>,
    crop: Option<Crop>,
    destination: Option<PathBuf>,
    sources: Vec<audio::Source>,
    selected_audio: HashSet<String>,
    audio_loading: bool,
    audio_error: Option<String>,
    choosing: bool,
    controller: Option<media::Controller>,
    encoders: Vec<Encoder>,
    encoder: Option<Encoder>,
    phase: Phase,
    elapsed: Duration,
    resumed: Option<Instant>,
    error: Option<String>,
    saved: Option<PathBuf>,
    closing: bool,
}

impl Application for Applet {
    type Executor = cosmic::executor::Default;
    type Flags = bool;
    type Message = Message;
    const APP_ID: &'static str = "io.github.k33wee.clippy-cord";

    fn core(&self) -> &cosmic::Core {
        &self.core
    }
    fn core_mut(&mut self) -> &mut cosmic::Core {
        &mut self.core
    }

    fn init(mut core: cosmic::Core, standalone: bool) -> (Self, Task) {
        core.window.show_headerbar = standalone;
        core.window.sharp_corners = true;
        core.window.show_close = standalone;
        let mut app = Self {
            core,
            standalone,
            popup: None,
            picker: None,
            mode: Mode::Screen,
            source: None,
            snapshot: None,
            image: None,
            selection: None,
            crop: None,
            destination: None,
            sources: Vec::new(),
            selected_audio: HashSet::new(),
            audio_loading: true,
            audio_error: None,
            choosing: false,
            controller: None,
            encoders: Vec::new(),
            encoder: None,
            phase: Phase::Idle,
            elapsed: Duration::ZERO,
            resumed: None,
            error: None,
            saved: None,
            closing: false,
        };
        let main = app.core.main_window_id().unwrap_or(window::Id::RESERVED);
        let title = app.set_window_title("Clippy Cord".into(), main);
        (
            app,
            Task::batch([
                title,
                cosmic::task::future(async {
                    Message::AudioLoaded(audio::discover().await.map_err(|e| format!("{e:#}")))
                }),
            ]),
        )
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        Some(Message::Close(id))
    }

    fn subscription(&self) -> Subscription<Message> {
        let backend = Subscription::run_with(0u8, |_| {
            iced::stream::channel(
                32,
                |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                    let controller = media::spawn(tx);
                    if output.send(Message::Controller(controller)).await.is_err() {
                        return;
                    }
                    while let Some(event) = rx.recv().await {
                        if output.send(Message::Backend(event)).await.is_err() {
                            return;
                        }
                    }
                },
            )
        });
        let mut subscriptions = vec![backend];
        if self.resumed.is_some() {
            subscriptions.push(iced::time::every(Duration::from_secs(1)).map(|_| Message::Tick));
        }
        if self.picker.is_some() {
            subscriptions.push(iced::event::listen_with(|event, _, _| match event {
                iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
                    ..
                }) => Some(Message::CancelRegion),
                _ => None,
            }));
        }
        Subscription::batch(subscriptions)
    }

    fn update(&mut self, message: Message) -> Task {
        match message {
            Message::TogglePopup if !self.standalone => {
                return if let Some(id) = self.popup.take() {
                    destroy_popup(id)
                } else {
                    self.open_popup()
                };
            }
            Message::Surface(action) => {
                return cosmic::task::message(cosmic::Action::Surface(action));
            }
            Message::Close(id) if self.picker == Some(id) => return self.cancel_region(),
            Message::Close(id) if self.popup == Some(id) => {
                self.popup = None;
                return destroy_popup(id);
            }
            Message::Close(id) if self.core.main_window_id() == Some(id) => {
                if self.phase != Phase::Idle {
                    self.closing = true;
                    return self.send(media::Command::Stop, Phase::Stopping);
                }
                return iced::exit();
            }
            Message::Mode(mode) if self.editable() && mode != self.mode => {
                self.clear_target();
                self.mode = mode;
                self.saved = None;
            }
            Message::SelectTarget if self.editable() => {
                self.clear_target();
                self.choosing = true;
                self.error = None;
                let mode = self.mode;
                return cosmic::task::future(async move {
                    let result = async {
                        let Some(capture) = portal::select(mode).await? else {
                            return anyhow::Ok(None);
                        };
                        let opened =
                            tokio::task::spawn_blocking(move || media::open(capture)).await??;
                        anyhow::Ok(Some((Arc::new(opened.0), opened.1)))
                    }
                    .await;
                    Message::TargetReady(result.map_err(|error| format!("{error:#}")))
                });
            }
            Message::TargetReady(result) => {
                self.choosing = false;
                match result {
                    Ok(Some((source, snapshot))) => {
                        self.source = Some(source);
                        // The picker draws with normalized coordinates, so a
                        // downscaled copy is enough; the full-resolution
                        // snapshot stays for crop math only. A 3440x1440
                        // RGBA handle is ~20 MB of texture per repaint.
                        let (width, height, rgba) = snapshot.thumbnail(1200);
                        self.image =
                            Some(iced::widget::image::Handle::from_rgba(width, height, rgba));
                        self.crop = Selection::between((0.0, 0.0), (1.0, 1.0))
                            .pixels(snapshot.width, snapshot.height);
                        self.snapshot = Some(snapshot);
                        if self.mode == Mode::Region {
                            self.crop = None;
                            let close = self
                                .popup
                                .take()
                                .map(destroy_popup)
                                .unwrap_or_else(Task::none);
                            // In panel mode every plain window is created as a
                            // panel-anchored surface and the picker ends up
                            // squeezed into the panel strip. A layer shell
                            // surface stretched over all four edges is the
                            // standard full-screen selection overlay.
                            let open = if self.standalone {
                                let (id, open) = window::open(window::Settings {
                                    size: iced::Size::new(1000.0, 640.0),
                                    min_size: Some(iced::Size::new(480.0, 340.0)),
                                    exit_on_close_request: false,
                                    decorations: false,
                                    platform_specific: window::settings::PlatformSpecific {
                                        application_id: Self::APP_ID.into(),
                                        ..Default::default()
                                    },
                                    ..Default::default()
                                });
                                self.picker = Some(id);
                                Task::batch([
                                    open.map(|_| cosmic::Action::None),
                                    self.set_window_title(
                                        "Choose a screen portion - Clippy Cord".into(),
                                        id,
                                    ),
                                ])
                            } else {
                                let id = window::Id::unique();
                                self.picker = Some(id);
                                cosmic::task::message(cosmic::Action::Surface(
                                    cosmic::surface::action::app_layer_shell::<Self>(
                                        |_app: &Self| cosmic::surface::action::LiveSettings {
                                            blur: Some(false),
                                            ..Default::default()
                                        },
                                        move |_app: &mut Self| {
                                            cosmic::iced::platform_specific::runtime::wayland::layer_surface::SctkLayerSurfaceSettings {
                                                id,
                                                layer: cosmic::cctk::sctk::shell::wlr_layer::Layer::Top,
                                                keyboard_interactivity: cosmic::cctk::sctk::shell::wlr_layer::KeyboardInteractivity::Exclusive,
                                                anchor: cosmic::cctk::sctk::shell::wlr_layer::Anchor::all(),
                                                namespace: "clippy-cord-region-picker".to_string(),
                                                exclusive_zone: -1,
                                                ..Default::default()
                                            }
                                        },
                                        Some(Box::new(|app: &Self| {
                                            app.picker_view().map(cosmic::Action::App)
                                        })),
                                    ),
                                ))
                            };
                            return close.chain(open);
                        }
                    }
                    Ok(None) => (),
                    Err(error) => self.error = Some(error),
                }
                return self.reopen_popup();
            }
            Message::RegionSelected(selection) if self.picker.is_some() => {
                self.selection = Some(selection)
            }
            Message::ConfirmRegion if self.picker.is_some() => {
                if let Some(crop) = self.selected_crop() {
                    self.crop = Some(crop);
                    self.image = None;
                    let id = self.picker.take().unwrap();
                    return self.close_picker(id).chain(self.reopen_popup());
                }
            }
            Message::CancelRegion => return self.cancel_region(),
            Message::ChooseFile if self.editable() => {
                self.choosing = true;
                self.error = None;
                return cosmic::task::future(async {
                    Message::FileChosen(
                        portal::choose_file()
                            .await
                            .map_err(|error| format!("{error:#}")),
                    )
                });
            }
            Message::FileChosen(result) => {
                self.choosing = false;
                match result {
                    Ok(Some(path)) => {
                        self.destination = Some(path);
                        self.saved = None;
                    }
                    Ok(None) => (),
                    Err(error) => self.error = Some(error),
                }
                return self.reopen_popup();
            }
            Message::RefreshAudio if self.editable() && !self.audio_loading => {
                self.audio_loading = true;
                return cosmic::task::future(async {
                    Message::AudioLoaded(
                        audio::discover()
                            .await
                            .map_err(|error| format!("{error:#}")),
                    )
                });
            }
            Message::AudioLoaded(result) => {
                self.audio_loading = false;
                match result {
                    Ok(sources) => {
                        let previous = self.selected_audio.len();
                        self.selected_audio
                            .retain(|name| sources.iter().any(|source| source.name == *name));
                        self.audio_error = (previous != self.selected_audio.len()).then(|| "A selected audio device disconnected. Review your sources before recording.".into());
                        self.sources = sources;
                    }
                    Err(error) => self.audio_error = Some(error),
                }
            }
            Message::AudioToggled(name, selected) if self.editable() => {
                if selected {
                    self.selected_audio.insert(name);
                } else {
                    self.selected_audio.remove(&name);
                }
            }
            Message::Controller(controller) => self.controller = Some(controller),
            Message::Backend(media::Event::Ready(encoders)) => self.encoders = encoders,
            Message::Backend(media::Event::Started { encoder }) => {
                self.encoder = Some(encoder);
                if !self.closing {
                    self.phase = Phase::Recording;
                }
                self.elapsed = Duration::ZERO;
                self.resumed = Some(Instant::now());
                // The popup would sit over the screen for the whole
                // recording; the panel icon already carries the state.
                if let Some(id) = self.popup.take() {
                    return destroy_popup(id);
                }
            }
            Message::Backend(media::Event::Paused(elapsed)) => {
                self.phase = Phase::Paused;
                self.elapsed = elapsed;
                self.resumed = None;
            }
            Message::Backend(media::Event::Resumed(elapsed)) => {
                self.phase = Phase::Recording;
                self.elapsed = elapsed;
                self.resumed = Some(Instant::now());
            }
            Message::Backend(media::Event::Finished(path)) => {
                self.phase = Phase::Idle;
                self.resumed = None;
                self.clear_target();
                self.destination = None;
                self.saved = Some(path);
                if self.closing {
                    return iced::exit();
                }
            }
            Message::Backend(media::Event::Failed(error)) => {
                eprintln!("Recording failed: {error}");
                self.phase = Phase::Idle;
                self.resumed = None;
                self.clear_target();
                self.error = Some(error);
                // A close request must not discard a recovery/error message.
                self.closing = false;
            }
            Message::Start if self.can_start() => {
                let request_audio = self
                    .sources
                    .iter()
                    .filter(|source| self.selected_audio.contains(&source.name))
                    .map(|source| source.name.clone())
                    .collect();
                let source = self.source.as_ref().unwrap().clone();
                let destination = match &self.destination {
                    Some(path) => path.clone(),
                    None => self.auto_destination(),
                };
                // Mix at the rate the selected devices actually run at; the
                // server default (and a sane fallback) covers the rest.
                let sample_rate = self
                    .sources
                    .iter()
                    .filter(|source| self.selected_audio.contains(&source.name))
                    .find_map(|source| source.rate)
                    .unwrap_or(48000);
                let crop = self.crop.unwrap();
                self.error = None;
                self.saved = None;
                // Otherwise the timer shows the previous recording's total
                // while the encoder chain is being probed.
                self.elapsed = Duration::ZERO;
                self.resumed = None;
                return self.send(
                    media::Command::Start {
                        source,
                        destination,
                        audio: request_audio,
                        crop,
                        sample_rate,
                    },
                    Phase::Starting,
                );
            }
            Message::Pause if self.phase == Phase::Recording => {
                return self.send(media::Command::Pause, Phase::Pausing);
            }
            Message::Resume if self.phase == Phase::Paused => {
                return self.send(media::Command::Resume, Phase::Resuming);
            }
            Message::Stop if matches!(self.phase, Phase::Recording | Phase::Paused) => {
                return self.send(media::Command::Stop, Phase::Stopping);
            }
            Message::DismissError => self.error = None,
            Message::Tick => (),
            _ => (),
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        if self.standalone {
            return container(self.controls())
                .class(cosmic::theme::Container::WindowBackground)
                .into();
        }
        let bytes: &'static [u8] = match self.phase {
            Phase::Idle => include_bytes!("../resources/icon.svg"),
            Phase::Paused | Phase::Pausing => include_bytes!("../resources/paused.svg"),
            _ => include_bytes!("../resources/recording.svg"),
        };
        let handle = widget::icon::from_svg_bytes(bytes).symbolic(self.phase == Phase::Idle);
        self.core
            .applet
            .icon_button_from_handle(handle)
            .on_press(Message::TogglePopup)
            .into()
    }

    fn view_window(&self, id: window::Id) -> Element<'_, Message> {
        if self.picker == Some(id) {
            return self.picker_view();
        }
        if self.standalone {
            container(self.controls())
                .class(cosmic::theme::Container::WindowBackground)
                .into()
        } else {
            self.core.applet.popup_container(self.controls()).into()
        }
    }

    fn style(&self) -> Option<iced::theme::Style> {
        if self.standalone {
            None
        } else {
            Some(cosmic::applet::style())
        }
    }
}

impl Applet {
    fn editable(&self) -> bool {
        self.phase == Phase::Idle && !self.choosing && self.picker.is_none()
    }

    fn can_start(&self) -> bool {
        self.editable()
            && self.source.is_some()
            && self.crop.is_some()
            && self.controller.is_some()
            && !self.encoders.is_empty()
            && !self.audio_loading
    }

    /// A ready-to-use destination in Videos with a timestamped name, bumped
    /// past any existing file: recordings never overwrite anything.
    fn auto_destination(&self) -> PathBuf {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let folder = {
            let videos = home.join("Videos");
            if videos.is_dir() { videos } else { home }
        };
        let stamp = chrono::Local::now().format("%Y-%m-%d %H-%M-%S");
        let mut path = folder.join(format!("Clippy Cord {stamp}.mp4"));
        let mut suffix = 2;
        while path.exists() {
            path = folder.join(format!("Clippy Cord {stamp} ({suffix}).mp4"));
            suffix += 1;
        }
        path
    }

    fn clear_target(&mut self) {
        self.source = None;
        self.snapshot = None;
        self.image = None;
        self.selection = None;
        self.crop = None;
    }

    fn selected_crop(&self) -> Option<Crop> {
        let snapshot = self.snapshot.as_ref()?;
        self.selection?.pixels(snapshot.width, snapshot.height)
    }

    fn send(&mut self, command: media::Command, phase: Phase) -> Task {
        if let Some(controller) = &self.controller {
            match controller.send(command) {
                Ok(()) => self.phase = phase,
                Err(error) => self.error = Some(error.to_string()),
            }
        }
        Task::none()
    }

    fn open_popup(&mut self) -> Task {
        let id = window::Id::unique();
        self.popup = Some(id);
        cosmic::surface::surface_task(cosmic::surface::action::app_popup::<Self>(
            |_| Default::default(),
            move |app| {
                let parent = app.core.main_window_id().unwrap_or(window::Id::RESERVED);
                app.core
                    .applet
                    .get_popup_settings(parent, id, Some((440, 760)), None, None)
            },
            None,
        ))
    }

    fn reopen_popup(&mut self) -> Task {
        if !self.standalone && self.popup.is_none() {
            self.open_popup()
        } else {
            Task::none()
        }
    }

    fn close_picker(&self, id: window::Id) -> Task {
        if self.standalone {
            window::close(id)
        } else {
            cosmic::task::message(cosmic::Action::Surface(
                cosmic::surface::action::destroy_layer_shell(id),
            ))
        }
    }

    fn cancel_region(&mut self) -> Task {
        if let Some(id) = self.picker.take() {
            self.clear_target();
            self.close_picker(id).chain(self.reopen_popup())
        } else {
            Task::none()
        }
    }

    fn controls(&self) -> Element<'_, Message> {
        let editable = self.editable();
        let mut content = column().spacing(16).width(Length::Fill).push(
            row()
                .spacing(10)
                .align_y(Alignment::Center)
                .push(widget::icon::from_name("media-record-symbolic").size(24))
                .push(
                    column()
                        .spacing(2)
                        .push(text::heading("Clippy Cord"))
                        .push(text::caption("Just your screen. Just what you need.")),
                ),
        );

        if self.phase == Phase::Starting {
            content = content.push(text::body("Starting the encoder..."));
        }
        if matches!(
            self.phase,
            Phase::Recording | Phase::Paused | Phase::Pausing | Phase::Stopping
        ) {
            let elapsed = self.elapsed
                + self
                    .resumed
                    .map(|instant| instant.elapsed())
                    .unwrap_or_default();
            let seconds = elapsed.as_secs();
            let time = if seconds >= 3600 {
                format!(
                    "{:02}:{:02}:{:02}",
                    seconds / 3600,
                    seconds / 60 % 60,
                    seconds % 60
                )
            } else {
                format!("{:02}:{:02}", seconds / 60, seconds % 60)
            };
            content = content.push(
                container(
                    column()
                        .spacing(8)
                        .push(
                            row()
                                .spacing(10)
                                .align_y(Alignment::Center)
                                .push(
                                    widget::icon::from_svg_bytes(
                                        if matches!(self.phase, Phase::Paused | Phase::Pausing) {
                                            include_bytes!("../resources/paused.svg").as_slice()
                                        } else {
                                            include_bytes!("../resources/recording.svg").as_slice()
                                        },
                                    )
                                    .icon()
                                    .size(24),
                                )
                                .push(text::heading(self.phase.label())),
                        )
                        .push(widget::text(time).size(40))
                        .push(text::caption(
                            self.encoder
                                .map(|encoder| encoder.label)
                                .unwrap_or("Preparing capture and encoder..."),
                        )),
                )
                .padding(16)
                .width(Length::Fill)
                .class(cosmic::theme::Container::Card),
            );
        }

        if self.phase == Phase::Idle {
            // Full-width radio rows: a horizontal chip row overflows narrow
            // panel popovers, which made the Window and Screen portion modes
            // impossible to reach.
            let mut modes = column().spacing(6);
            for mode in [Mode::Screen, Mode::Window, Mode::Region] {
                modes = modes.push(
                    widget::radio(mode.label(), mode, Some(self.mode), Message::Mode)
                        .width(Length::Fill),
                );
            }
            let target_label = if let Some(crop) = self.crop {
                format!("{} - {} x {}", self.mode.label(), crop.width, crop.height)
            } else if self.picker.is_some() {
                "Select a portion in the preview window".into()
            } else {
                match self.mode {
                    Mode::Screen => "Choose the display to record",
                    Mode::Window => "Choose one window to record",
                    Mode::Region => "Choose a display, then drag a rectangle",
                }
                .into()
            };
            content = content.push(
                column()
                    .spacing(10)
                    .push(text::caption_heading("Capture"))
                    .push(modes)
                    .push(text::body(target_label))
                    .push(
                        button::standard(if self.choosing {
                            "Waiting for your choice..."
                        } else if self.source.is_some() {
                            "Change selection..."
                        } else {
                            "Choose what to record..."
                        })
                        .on_press_maybe(editable.then_some(Message::SelectTarget))
                        .width(Length::Fill),
                    ),
            );

            let mut audio_section = column().spacing(8)
                .push(row().align_y(Alignment::Center).spacing(8)
                    .push(text::caption_heading("Audio"))
                    .push(widget::Space::new().width(Length::Fill))
                    .push(button::text(if self.audio_loading { "Loading..." } else { "Refresh" })
                        .on_press_maybe((editable && !self.audio_loading).then_some(Message::RefreshAudio))))
                .push(text::caption("Select any combination of outputs and microphones.\nLeave all off for a silent recording."));
            let mut devices = column().spacing(8);
            for source in &self.sources {
                let name = source.name.clone();
                let mut checkbox = widget::checkbox(self.selected_audio.contains(&name))
                    .label(source.label.clone());
                if editable {
                    checkbox =
                        checkbox.on_toggle(move |value| Message::AudioToggled(name.clone(), value));
                }
                devices = devices.push(checkbox);
            }
            if self.sources.is_empty() && !self.audio_loading {
                devices = devices.push(text::caption(
                    "No audio devices found. Silent recording is still available.",
                ));
            }
            audio_section = audio_section.push(
                container(widget::scrollable(devices))
                    .height(Length::Shrink)
                    .max_height(140),
            );
            if let Some(error) = &self.audio_error {
                audio_section = audio_section.push(text::caption(error));
            }
            content = content.push(audio_section);
            content = content.push(
                column()
                    .spacing(8)
                    .push(text::caption_heading("Save to"))
                    .push(text::caption(
                        self.destination
                            .as_ref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_else(|| {
                                format!(
                                    "Videos/Clippy Cord {}.mp4 (automatic)",
                                    chrono::Local::now().format("%Y-%m-%d %H-%M-%S")
                                )
                            }),
                    ))
                    .push(
                        button::standard("Change file...")
                            .width(Length::Fill)
                            .on_press_maybe(editable.then_some(Message::ChooseFile)),
                    ),
            );
        } else {
            if let Some(path) = &self.destination {
                content = content.push(text::caption(format!("Saving to {}", path.display())));
            }
            content = content.push(text::caption(format!(
                "{} - {} audio source{}",
                self.mode.label(),
                self.selected_audio.len(),
                if self.selected_audio.len() == 1 {
                    ""
                } else {
                    "s"
                }
            )));
        }

        if let Some(error) = &self.error {
            content = content.push(
                container(
                    column()
                        .spacing(8)
                        .push(text::body(error))
                        .push(button::text("Dismiss").on_press(Message::DismissError)),
                )
                .padding(12)
                .width(Length::Fill)
                .class(cosmic::theme::Container::Card),
            );
        }
        if let Some(path) = &self.saved {
            content = content.push(text::body(format!("Recording saved\n{}", path.display())));
        }

        let controls: Element<'_, Message> = match self.phase {
            Phase::Idle => button::suggested(if self.encoders.is_empty() && self.error.is_none() {
                "Checking encoders..."
            } else {
                "Start recording"
            })
            .on_press_maybe(self.can_start().then_some(Message::Start))
            .width(Length::Fill)
            .into(),
            Phase::Recording | Phase::Paused => row()
                .spacing(8)
                .push(
                    button::standard(if self.phase == Phase::Paused {
                        "Resume"
                    } else {
                        "Pause"
                    })
                    .on_press(if self.phase == Phase::Paused {
                        Message::Resume
                    } else {
                        Message::Pause
                    })
                    .width(Length::Fill),
                )
                .push(
                    button::destructive("Stop & save")
                        .on_press(Message::Stop)
                        .width(Length::Fill),
                )
                .into(),
            _ => button::standard(self.phase.label())
                .width(Length::Fill)
                .into(),
        };
        content = content.push(controls);
        if self.phase == Phase::Idle {
            content = content.push(text::caption(
                if let Some(encoder) = self.encoders.first() {
                    if encoder.hardware {
                        format!("{} - up to 30 fps", encoder.label)
                    } else {
                        "Fast CPU encoding - up to 30 fps\nNo usable hardware encoder was found."
                            .into()
                    }
                } else {
                    "Hardware encoding is used whenever available.".into()
                },
            ));
        }
        container(widget::scrollable(content).height(Length::Fill))
            .padding(20)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn picker_view(&self) -> Element<'_, Message> {
        let Some(snapshot) = &self.snapshot else {
            return text::body("No screen selected").into();
        };
        let Some(image) = &self.image else {
            return text::body("No preview available").into();
        };
        let overlay = widget::canvas(region::Picker {
            width: snapshot.width,
            height: snapshot.height,
            selection: self.selection,
        })
        .width(Length::Fill)
        .height(Length::Fill);
        let picker = iced::widget::Stack::new()
            .push(
                widget::image(image.clone())
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .content_fit(iced::ContentFit::Contain),
            )
            .push(overlay);
        let dimensions = self
            .selected_crop()
            .map(|crop| format!("{} x {} pixels", crop.width, crop.height))
            .unwrap_or_else(|| "Drag a rectangle over the part you want to record".into());
        container(
            column()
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
                    row()
                        .spacing(12)
                        .align_y(Alignment::Center)
                        .push(text::body(dimensions))
                        .push(widget::Space::new().width(Length::Fill))
                        .push(button::standard("Cancel").on_press(Message::CancelRegion))
                        .push(
                            button::suggested("Use selection").on_press_maybe(
                                self.selected_crop().map(|_| Message::ConfirmRegion),
                            ),
                        ),
                ),
        )
        .padding(16)
        .width(Length::Fill)
        .height(Length::Fill)
        .class(cosmic::theme::Container::WindowBackground)
        .into()
    }
}

fn column<'a>() -> widget::Column<'a, Message, cosmic::Theme, cosmic::Renderer> {
    widget::Column::new()
}

fn row<'a>() -> widget::Row<'a, Message, cosmic::Theme, cosmic::Renderer> {
    widget::Row::new()
}

fn destroy_popup(id: window::Id) -> Task {
    iced::platform_specific::shell::commands::popup::destroy_popup(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_states_are_explicit_and_distinguishable() {
        assert_ne!(Phase::Recording.label(), Phase::Paused.label());
        assert_ne!(Phase::Paused.label(), Phase::Stopping.label());
    }
}
