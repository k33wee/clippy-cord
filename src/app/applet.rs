//! Applet state, commands, and the recording session.
//!
//! The parent module re-exports the public types. The view lives here so it
//! can read this module's private fields.

mod view;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cosmic::app::ApplicationExt;
use cosmic::iced::window;
use cosmic::iced::{self, Subscription};
use cosmic::widget::{self, container};
use cosmic::{Application, Element};
use futures_util::SinkExt;

use crate::audio;
use crate::encoder::Encoder;
use crate::geometry::Crop;
use crate::geometry::Selection;
use crate::media;
use crate::portal;
use crate::portal::Mode;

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Home,
    Capture,
    Audio,
    Settings,
    About,
}

#[derive(Clone, Debug)]
pub enum Message {
    TogglePopup,
    Close(window::Id),
    Surface(cosmic::surface::Action<Message>),
    Mode(Mode),
    TargetReady(Result<Option<(Arc<media::Source>, media::Snapshot)>, String>),
    RegionSelected(Selection),
    ConfirmRegion,
    CancelRegion,
    ChooseFile,
    FileChosen(Result<Option<PathBuf>, String>),
    RefreshAudio,
    AudioLoaded(Result<Vec<audio::Source>, String>),
    AudioToggled { name: String, enabled: bool },
    Controller(media::Controller),
    Backend(media::Event),
    Start,
    Pause,
    Resume,
    Stop,
    Tick,
    DismissError,
    ToggleViaIpc,
    ShortcutFocused(window::Id),
    ShortcutUnfocused(window::Id),
    ShortcutSized(window::Id, iced::Size),
    ShortcutUnfocusSettled(u64),
    DismissShortcut,
    ShowCapture,
    ShowAudio,
    ShowSettings,
    ShowAbout,
    ShowHome,
    OpenLink(&'static str),
    LinkOpened,
}

pub struct Applet {
    core: cosmic::Core,
    standalone: bool,
    popup: Option<window::Id>,
    /// Centered layer surface opened by the keyboard shortcut.
    shortcut: Option<window::Id>,
    /// Portal dialogs cannot sit under that layer, so it is closed and restored.
    restore_shortcut: bool,
    /// Set once the centered card has keyboard focus. Earlier unfocus events
    /// are the shortcut key itself and must not dismiss the card.
    shortcut_focused_at: Option<Instant>,
    /// Bumped when the shortcut is toggled or closed, so a late unfocus
    /// cannot reopen the race against `--toggle`.
    shortcut_epoch: u64,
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
    page: Page,
    /// Start opened the portal. Recording begins when that choice is ready,
    /// instead of waiting for a second button press.
    pending_start: bool,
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
        // `standalone` is the application flag: a normal window, rather than a panel applet.
        core.window.show_headerbar = standalone;
        core.window.sharp_corners = true;
        core.window.show_close = standalone;
        // COSMIC Panel drops a new layer surface when the applet pushes a
        // corner radius before the first configure.
        core.set_auto_corner_radius(cosmic::core::Auto::Window | cosmic::core::Auto::Popup);
        let mut app = Self {
            core,
            standalone,
            popup: None,
            shortcut: None,
            restore_shortcut: false,
            shortcut_focused_at: None,
            shortcut_epoch: 0,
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
            page: Page::Home,
            pending_start: false,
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
        let mut subscriptions = vec![backend, crate::ipc::toggle_watcher()];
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
        } else if self.page != Page::Home {
            subscriptions.push(iced::event::listen_with(|event, _, _| match event {
                iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
                    ..
                }) => Some(Message::ShowHome),
                _ => None,
            }));
        } else if self.shortcut.is_some() {
            subscriptions.push(iced::event::listen_with(|event, _, _| match event {
                iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
                    ..
                }) => Some(Message::DismissShortcut),
                _ => None,
            }));
        }
        // Always listen. The first configure can arrive before a subscription
        // that is created only after `shortcut` is set.
        if !self.standalone {
            subscriptions.push(iced::event::listen_with(shortcut_surface_event));
        }
        Subscription::batch(subscriptions)
    }

    fn update(&mut self, message: Message) -> Task {
        match message {
            Message::TogglePopup if !self.standalone => {
                if self.shortcut.is_some() {
                    return self.close_shortcut();
                }
                return if let Some(id) = self.popup.take() {
                    destroy_popup(id)
                } else {
                    self.open_popup()
                };
            }
            Message::ToggleViaIpc if !self.standalone && self.picker.is_none() => {
                // A keybinding can unfocus the card before this message arrives.
                // Drop that pending close so the toggle itself decides.
                self.shortcut_epoch = self.shortcut_epoch.wrapping_add(1);
                if self.shortcut.is_some() || self.popup.is_some() {
                    return self.close_foreground();
                }
                return self.open_shortcut();
            }
            Message::DismissShortcut => return self.close_shortcut(),
            Message::ShortcutFocused(id) if self.shortcut == Some(id) => {
                self.shortcut_focused_at.get_or_insert_with(Instant::now);
                // A focus bounce from the keybinding cancels a pending close.
                self.shortcut_epoch = self.shortcut_epoch.wrapping_add(1);
            }
            Message::ShortcutUnfocused(id)
                if self.shortcut == Some(id) && !self.choosing && self.picker.is_none() =>
            {
                let Some(focused_at) = self.shortcut_focused_at else {
                    return Task::none();
                };
                if focused_at.elapsed() < Duration::from_millis(600) {
                    return Task::none();
                }
                self.shortcut_epoch = self.shortcut_epoch.wrapping_add(1);
                let epoch = self.shortcut_epoch;
                return cosmic::task::future(async move {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Message::ShortcutUnfocusSettled(epoch)
                });
            }
            Message::ShortcutSized(id, size) if self.shortcut == Some(id) => {
                return iced::platform_specific::shell::commands::layer_surface::set_input_zone(
                    id,
                    Some(vec![view::shortcut_input_zone(size)]),
                );
            }
            Message::ShortcutUnfocusSettled(epoch)
                if epoch == self.shortcut_epoch
                    && self.shortcut.is_some()
                    && !self.choosing
                    && self.picker.is_none() =>
            {
                return self.close_shortcut();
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
                self.pending_start = false;
                self.mode = mode;
                self.saved = None;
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
                                            view::picker(app).map(cosmic::Action::App)
                                        })),
                                    ),
                                ))
                            };
                            return close.chain(open);
                        }
                        let task = self.reopen_popup();
                        if self.take_pending_start() {
                            return task.chain(self.begin_recording());
                        }
                        return task;
                    }
                    Ok(None) => self.pending_start = false,
                    Err(error) => {
                        self.pending_start = false;
                        self.error = Some(error);
                    }
                }
                return self.reopen_popup();
            }
            Message::RegionSelected(selection) if self.picker.is_some() => {
                self.selection = Some(selection)
            }
            Message::ConfirmRegion => {
                let Some(crop) = self.selected_crop() else {
                    return Task::none();
                };
                let Some(id) = self.picker.take() else {
                    return Task::none();
                };
                self.crop = Some(crop);
                self.image = None;
                let task = self.close_picker(id).chain(self.reopen_popup());
                if self.take_pending_start() {
                    return task.chain(self.begin_recording());
                }
                return task;
            }
            Message::CancelRegion => return self.cancel_region(),
            Message::ChooseFile if self.editable() => {
                self.choosing = true;
                self.error = None;
                return self.suspend_shortcut().chain(cosmic::task::future(async {
                    Message::FileChosen(
                        portal::choose_file()
                            .await
                            .map_err(|error| format!("{error:#}")),
                    )
                }));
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
            Message::AudioToggled { name, enabled } if self.editable() => {
                if enabled {
                    self.selected_audio.insert(name);
                } else {
                    self.selected_audio.remove(&name);
                }
            }
            Message::Controller(controller) => self.controller = Some(controller),
            Message::Backend(media::Event::Ready(encoders)) => self.encoders = encoders,
            Message::Backend(media::Event::Started { encoder }) => {
                self.encoder = Some(encoder);
                self.page = Page::Home;
                if !self.closing {
                    self.phase = Phase::Recording;
                }
                self.elapsed = Duration::ZERO;
                self.resumed = Some(Instant::now());
                // The popup would sit over the screen for the whole
                // recording; the panel icon already carries the state.
                self.restore_shortcut = false;
                return self.close_foreground();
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
                self.page = Page::Home;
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
                self.page = Page::Home;
                self.pending_start = false;
                self.resumed = None;
                self.clear_target();
                self.error = Some(error);
                // A close request must not discard a recovery/error message.
                self.closing = false;
            }
            Message::Start if self.can_begin() => {
                self.pending_start = true;
                self.page = Page::Home;
                return self.suspend_shortcut().chain(self.select_target());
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
            Message::ShowCapture => self.page = Page::Capture,
            Message::ShowAudio => self.page = Page::Audio,
            Message::ShowSettings => self.page = Page::Settings,
            Message::ShowAbout => self.page = Page::About,
            Message::ShowHome => self.page = Page::Home,
            Message::OpenLink(url) => {
                return cosmic::task::future(async move {
                    match tokio::process::Command::new("xdg-open")
                        .arg(url)
                        .status()
                        .await
                    {
                        Ok(status) if status.success() => {}
                        result => eprintln!("Could not open link: {result:?}"),
                    }
                    Message::LinkOpened
                });
            }
            Message::LinkOpened | Message::Tick => (),
            _ => (),
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        if self.standalone {
            return container(view::popup(self))
                .class(cosmic::theme::Container::WindowBackground)
                .into();
        }
        let bytes: &'static [u8] = match self.phase {
            Phase::Idle => include_bytes!("../../resources/icon.svg"),
            Phase::Paused | Phase::Pausing => include_bytes!("../../resources/paused.svg"),
            _ => include_bytes!("../../resources/recording.svg"),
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
            return view::picker(self);
        }
        if self.shortcut == Some(id) {
            return view::shortcut(self);
        }
        if self.standalone {
            container(view::popup(self))
                .class(cosmic::theme::Container::WindowBackground)
                .into()
        } else {
            self.core.applet.popup_container(view::popup(self)).into()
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

    fn can_begin(&self) -> bool {
        self.editable()
            && self.controller.is_some()
            && !self.encoders.is_empty()
            && !self.audio_loading
    }

    fn can_start(&self) -> bool {
        self.can_begin() && self.source.is_some() && self.crop.is_some()
    }

    fn take_pending_start(&mut self) -> bool {
        let pending = self.pending_start;
        self.pending_start = false;
        pending && self.can_start()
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
        if self.phase != Phase::Idle {
            self.page = Page::Home;
        }
        let id = window::Id::unique();
        self.popup = Some(id);
        self.restore_shortcut = false;
        cosmic::surface::surface_task(cosmic::surface::action::app_popup::<Self>(
            |_| Default::default(),
            move |app| {
                let parent = app.core.main_window_id().unwrap_or(window::Id::RESERVED);
                app.core
                    .applet
                    .get_popup_settings(parent, id, Some((440, 620)), None, None)
            },
            None,
        ))
    }

    fn reopen_popup(&mut self) -> Task {
        if self.standalone || self.popup.is_some() || self.shortcut.is_some() {
            return Task::none();
        }
        if self.restore_shortcut {
            self.restore_shortcut = false;
            self.open_shortcut()
        } else {
            self.open_popup()
        }
    }

    fn open_shortcut(&mut self) -> Task {
        if self.phase != Phase::Idle {
            self.page = Page::Home;
        }
        let id = window::Id::unique();
        self.shortcut = Some(id);
        self.shortcut_focused_at = None;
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
                        keyboard_interactivity:
                            cosmic::cctk::sctk::shell::wlr_layer::KeyboardInteractivity::OnDemand,
                        // The panel's layer proxy never configures a surface
                        // that asks for both a fixed width and a fixed height.
                        // Anchor every edge, leave the size unset, and center
                        // the card in the view.
                        anchor: cosmic::cctk::sctk::shell::wlr_layer::Anchor::all(),
                        namespace: "clippy-cord".to_string(),
                        exclusive_zone: -1,
                        size: Some((None, None)),
                        size_limits: iced::Limits::NONE.min_width(1.0).min_height(1.0),
                        ..Default::default()
                    }
                },
                Some(Box::new(|app: &Self| {
                    view::shortcut(app).map(cosmic::Action::App)
                })),
            ),
        ))
    }

    fn close_shortcut(&mut self) -> Task {
        self.restore_shortcut = false;
        self.shortcut_focused_at = None;
        self.shortcut
            .take()
            .map(destroy_layer)
            .unwrap_or_else(Task::none)
    }

    /// Hide the centered surface while a portal dialog is open, then bring it back.
    fn suspend_shortcut(&mut self) -> Task {
        if self.shortcut.is_none() {
            return Task::none();
        }
        self.restore_shortcut = true;
        self.shortcut
            .take()
            .map(destroy_layer)
            .unwrap_or_else(Task::none)
    }

    fn close_foreground(&mut self) -> Task {
        let popup = self.popup.take().map(destroy_popup);
        let shortcut = self.shortcut.take().map(destroy_layer);
        self.restore_shortcut = false;
        self.shortcut_focused_at = None;
        match (popup, shortcut) {
            (Some(popup), Some(shortcut)) => popup.chain(shortcut),
            (Some(task), None) | (None, Some(task)) => task,
            (None, None) => Task::none(),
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
            self.pending_start = false;
            self.clear_target();
            self.close_picker(id).chain(self.reopen_popup())
        } else {
            Task::none()
        }
    }

    fn select_target(&mut self) -> Task {
        self.clear_target();
        self.choosing = true;
        self.error = None;
        let mode = self.mode;
        cosmic::task::future(async move {
            let result = async {
                let Some(capture) = portal::select(mode).await? else {
                    return anyhow::Ok(None);
                };
                let opened = tokio::task::spawn_blocking(move || media::open(capture)).await??;
                anyhow::Ok(Some((Arc::new(opened.0), opened.1)))
            }
            .await;
            Message::TargetReady(result.map_err(|error| format!("{error:#}")))
        })
    }

    fn begin_recording(&mut self) -> Task {
        let request_audio = self
            .sources
            .iter()
            .filter(|source| self.selected_audio.contains(&source.name))
            .map(|source| source.name.clone())
            .collect();
        let source = self
            .source
            .clone()
            .expect("recording starts only after a capture source is open");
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
        let crop = self
            .crop
            .expect("recording starts only after a crop is chosen");
        self.error = None;
        self.saved = None;
        // Otherwise the timer shows the previous recording's total
        // while the encoder chain is being probed.
        self.elapsed = Duration::ZERO;
        self.resumed = None;
        self.send(
            media::Command::Start {
                source,
                destination,
                audio: request_audio,
                crop,
                sample_rate,
            },
            Phase::Starting,
        )
    }
}

fn destroy_popup(id: window::Id) -> Task {
    iced::platform_specific::shell::commands::popup::destroy_popup(id)
}

fn destroy_layer(id: window::Id) -> Task {
    iced::platform_specific::shell::commands::layer_surface::destroy_layer_surface(id)
}

fn shortcut_surface_event(
    event: iced::Event,
    _status: iced::event::Status,
    id: window::Id,
) -> Option<Message> {
    use cosmic::iced::core::event::{PlatformSpecific, wayland};

    match event {
        iced::Event::Window(window::Event::Focused) => Some(Message::ShortcutFocused(id)),
        iced::Event::Window(window::Event::Unfocused) => Some(Message::ShortcutUnfocused(id)),
        iced::Event::Window(window::Event::Resized(size)) => Some(Message::ShortcutSized(id, size)),
        iced::Event::PlatformSpecific(PlatformSpecific::Wayland(wayland::Event::Layer(
            wayland::LayerEvent::Focused,
            _,
            id,
        ))) => Some(Message::ShortcutFocused(id)),
        iced::Event::PlatformSpecific(PlatformSpecific::Wayland(wayland::Event::Layer(
            wayland::LayerEvent::Unfocused,
            _,
            id,
        ))) => Some(Message::ShortcutUnfocused(id)),
        _ => None,
    }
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
