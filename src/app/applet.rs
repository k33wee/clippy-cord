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
use crate::border_process;
use crate::encoder::Encoder;
use crate::geometry::Crop;
use crate::geometry::Selection;
use crate::media;
use crate::portal;
use crate::portal::Mode;
use crate::quality::QualityProfile as Profile;
use crate::quality::{FrameRate, Quality, Resolution};
use crate::settings::{self, Settings};
use crate::tray;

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
    /// The encoder is starting behind a countdown; nothing is written yet.
    Countdown,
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
            Self::Countdown => "Get ready",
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
    QualityProfile(Profile),
    QualityFrameRate(FrameRate),
    QualityResolution(Resolution),
    TargetReady(Result<Option<(Arc<media::Source>, media::Snapshot)>, String>),
    RegionSelected(Selection),
    ConfirmRegion,
    CancelRegion,
    ForgetTarget,
    ChooseFile,
    ChooseFolder,
    FolderChosen(Result<Option<PathBuf>, String>),
    ResetFolder,
    Saved,
    FileChosen(Result<Option<PathBuf>, String>),
    RefreshAudio,
    AudioLoaded(Result<Vec<audio::Source>, String>),
    AudioToggled {
        name: String,
        enabled: bool,
    },
    Controller(media::Controller),
    Backend(media::Event),
    Start,
    Pause,
    Resume,
    Stop,
    ToggleCountdown(bool),
    ToggleMic,
    /// The countdown is over and the surfaces have had time to close.
    CountdownElapsed,
    /// The popup has finished closing: start the encoder now.
    BeginNow(StartRequest),
    CountdownTick,
    /// Something was asked of the status-area indicator.
    Tray(tray::Action),
    TrayOpen,
    CancelCountdown,
    Tick,
    DismissError,
    ToggleViaIpc,
    /// `--stop`: stop the recording, without opening anything. The reply says
    /// whether there was one.
    StopViaIpc(Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<bool>>>>),
    ShortcutFocused(window::Id),
    ShortcutUnfocused(window::Id),
    /// A layer surface has its size: from its first configure, which iced
    /// reports as `Opened`, or from a later `Resized`.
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

/// Everything the recorder needs to start one recording.
#[derive(Clone, Debug)]
pub struct StartRequest {
    source: Arc<media::Source>,
    destination: PathBuf,
    audio: Vec<String>,
    crop: Crop,
    sample_rate: u32,
    quality: Quality,
}

/// How long the countdown runs.
const COUNTDOWN: Duration = Duration::from_secs(3);
/// How long a closing popup's dismissal animation takes. The encoder is
/// attached only after it, so the app's own closing surface is never in the
/// first frames.
const DISMISSAL: Duration = Duration::from_millis(350);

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
    /// The click-through border around a recorded region, while one is
    /// being recorded: a child process (see `border_process`), which ends
    /// with the recording.
    border: Option<std::process::Child>,
    mode: Mode,
    quality: Quality,
    /// Whether a countdown runs before a screen recording starts.
    countdown: bool,
    /// Whether the last screen or window choice is remembered, so Start
    /// will not ask again.
    remembered_target: bool,
    source: Option<Arc<media::Source>>,
    snapshot: Option<media::Snapshot>,
    image: Option<iced::widget::image::Handle>,
    selection: Option<Selection>,
    crop: Option<Crop>,
    destination: Option<PathBuf>,
    /// Where recordings with an automatic name are saved; `None` is Videos.
    folder: Option<PathBuf>,
    sources: Vec<audio::Source>,
    selected_audio: HashSet<String>,
    audio_loading: bool,
    audio_error: Option<String>,
    choosing: bool,
    controller: Option<media::Controller>,
    encoders: Vec<Encoder>,
    encoder: Option<Encoder>,
    /// The status-area indicator, while a recording runs.
    tray: Option<tray::Handle>,
    /// Whether the recording's microphones are muted right now.
    mic_muted: bool,
    /// The end of a running countdown.
    countdown_ends: Option<Instant>,
    /// The countdown is over but the encoder was not ready yet: release the
    /// recording as soon as it is.
    release_when_started: bool,
    /// The encoder has started (it may still be held for a countdown).
    encoder_started: bool,
    /// The popup or shortcut card was closed to keep it out of the recording.
    closed_for_start: bool,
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
            border: None,
            mode: Mode::Screen,
            quality: Quality::default(),
            countdown: true,
            remembered_target: false,
            source: None,
            snapshot: None,
            image: None,
            selection: None,
            crop: None,
            destination: None,
            folder: None,
            sources: Vec::new(),
            selected_audio: HashSet::new(),
            audio_loading: true,
            audio_error: None,
            choosing: false,
            controller: None,
            encoders: Vec::new(),
            encoder: None,
            mic_muted: false,
            tray: None,
            countdown_ends: None,
            release_when_started: false,
            encoder_started: false,
            closed_for_start: false,
            phase: Phase::Idle,
            elapsed: Duration::ZERO,
            resumed: None,
            error: None,
            saved: None,
            closing: false,
            page: Page::Home,
            pending_start: false,
        };
        // Settings survive a restart. The audio selection is only names until
        // the device list arrives and prunes the ones that are gone.
        let saved = settings::load();
        app.mode = saved.mode;
        app.remembered_target = portal::has_token(settings::config_root().as_deref(), app.mode);
        app.quality = saved.quality;
        app.countdown = saved.countdown;
        app.selected_audio = saved.audio.into_iter().collect();
        app.folder = saved.folder;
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
        if self.countdown_ends.is_some() {
            subscriptions.push(
                iced::time::every(Duration::from_millis(100)).map(|_| Message::CountdownTick),
            );
        }
        // Served for exactly as long as there is a handle: dropping it ends
        // the subscription, and with it the indicator.
        if let Some(tray) = &self.tray {
            subscriptions.push(tray::subscription(tray.clone()).map(Message::Tray));
        }
        if self.countdown_ends.is_some() {
            subscriptions.push(iced::event::listen_with(|event, _, _| match event {
                iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
                    ..
                }) => Some(Message::CancelCountdown),
                _ => None,
            }));
        } else if self.picker.is_some() {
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
            Message::StopViaIpc(reply) => {
                let running = matches!(
                    self.phase,
                    Phase::Recording | Phase::Pausing | Phase::Paused | Phase::Resuming
                );
                let counting = self.countdown_ends.is_some();
                if running {
                    // Stops and saves, without opening anything.
                    let _ = self.send(media::Command::Stop, Phase::Stopping);
                } else if counting {
                    // A countdown is a recording about to happen.
                    let _ = self.update(Message::CancelCountdown);
                }
                if let Ok(mut reply) = reply.lock()
                    && let Some(reply) = reply.take()
                {
                    let _ = reply.send(running || counting);
                }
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
                self.remembered_target =
                    portal::has_token(settings::config_root().as_deref(), mode);
                return self.persist();
            }
            Message::ToggleCountdown(on) if self.editable() => {
                self.countdown = on;
                return self.persist();
            }
            Message::QualityProfile(profile) if self.editable() => {
                self.quality.profile = profile;
                return self.persist();
            }
            Message::QualityFrameRate(frame_rate) if self.editable() => {
                self.quality.frame_rate = frame_rate;
                return self.persist();
            }
            Message::QualityResolution(resolution) if self.editable() => {
                // The crop is in captured pixels, so it survives a change of
                // the encoded size.
                self.quality.resolution = resolution;
                return self.persist();
            }
            Message::ChooseFolder if self.editable() => {
                self.choosing = true;
                self.error = None;
                return self.suspend_shortcut().chain(cosmic::task::future(async {
                    Message::FolderChosen(
                        portal::choose_folder()
                            .await
                            .map_err(|error| format!("{error:#}")),
                    )
                }));
            }
            Message::FolderChosen(result) => {
                self.choosing = false;
                match result {
                    Ok(Some(path)) => self.folder = Some(path),
                    Ok(None) => (),
                    Err(error) => self.error = Some(error),
                }
                return self.reopen_popup().chain(self.persist());
            }
            Message::ResetFolder if self.editable() => {
                self.folder = None;
                return self.persist();
            }
            Message::Saved => (),
            Message::ResetFolder => (),
            Message::TargetReady(result) => {
                self.choosing = false;
                match result {
                    Ok(Some((source, snapshot))) => {
                        self.source = Some(source);
                        self.remembered_target =
                            portal::has_token(settings::config_root().as_deref(), self.mode);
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
                            let countdown = settings::countdown_applies(self.countdown, self.mode);
                            return task.chain(self.start_recording(countdown));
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
                    let countdown = settings::countdown_applies(self.countdown, self.mode);
                    return task.chain(self.start_recording(countdown));
                }
                return task;
            }
            Message::CancelRegion => return self.cancel_region(),
            Message::ForgetTarget if self.editable() => {
                // Ask for the screen or window again on the next recording.
                if let Some(root) = settings::config_root() {
                    portal::forget_tokens(&root);
                }
                self.remembered_target = false;
            }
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
                        let removed = settings::prune_missing(&mut self.selected_audio, &sources);
                        self.sources = sources;
                        if removed != 0 {
                            self.audio_error = Some("A selected audio device disconnected. Review your sources before recording.".into());
                            // Keep the saved selection in step with what exists.
                            return self.persist();
                        }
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
                return self.persist();
            }
            Message::Controller(controller) => self.controller = Some(controller),
            Message::Backend(media::Event::Ready(encoders)) => self.encoders = encoders,
            Message::Backend(media::Event::Started { encoder }) => {
                self.encoder = Some(encoder);
                self.page = Page::Home;
                // Every recording starts with the microphones live.
                self.mic_muted = false;
                // The popup would sit over the screen for the whole
                // recording; the panel icon already carries the state.
                self.restore_shortcut = false;
                self.encoder_started = true;
                // A region recording shows where it is recording, for as
                // long as it records. Not yet during a countdown, when the
                // popup is still open: the border comes once that is gone,
                // in `CountdownElapsed`.
                if self.countdown_ends.is_some() {
                    // Still counting down. The recorder is ready and held.
                    return Task::none();
                }
                self.show_border();
                if self.release_when_started {
                    self.release_when_started = false;
                    // The countdown is over and the popup is gone: record.
                    self.phase = Phase::Countdown;
                    self.tray = Some(tray::Handle::new(tray::State::default()));
                    return self.release();
                }
                if !self.closing {
                    self.phase = Phase::Recording;
                    // The indicator appears when recording does, not while a
                    // countdown still runs.
                    self.tray = Some(tray::Handle::new(tray::State::default()));
                }
                self.elapsed = Duration::ZERO;
                self.resumed = Some(Instant::now());
                return self.close_foreground();
            }
            Message::Backend(media::Event::Abandoned) => {
                self.tray = None;
                self.hide_border();
                self.countdown_ends = None;
                self.release_when_started = false;
                self.encoder_started = false;
                self.phase = Phase::Idle;
                self.resumed = None;
                // Drops the capture: its portal session closes with it.
                self.clear_target();
            }
            Message::BeginNow(request) if self.phase == Phase::Starting => {
                return self.dispatch(request, false, Phase::Starting);
            }
            Message::CountdownTick => {
                if let Some(end) = self.countdown_ends
                    && Instant::now() >= end
                {
                    self.countdown_ends = None;
                    // Close the counting surface first; the dismissal
                    // animation must be over before anything is recorded.
                    return self.close_for_start().chain(cosmic::task::future(async {
                        tokio::time::sleep(DISMISSAL).await;
                        Message::CountdownElapsed
                    }));
                }
            }
            Message::CountdownElapsed => {
                if self.phase != Phase::Countdown {
                    return Task::none();
                }
                self.phase = Phase::Starting;
                // The popup has been closed and its dismissal has had time to
                // settle: nothing of ours is on the screen but the border.
                self.show_border();
                if self.encoder_started {
                    return self.release();
                }
                self.release_when_started = true;
            }
            Message::CancelCountdown if self.countdown_ends.is_some() => {
                self.countdown_ends = None;
                self.phase = Phase::Idle;
                self.resumed = None;
                self.encoder_started = false;
                // Nothing was written; this drops the held recording, and
                // dropping the capture closes its portal session.
                self.clear_target();
                return self.send(media::Command::Stop, Phase::Idle);
            }
            Message::Backend(media::Event::Paused(elapsed)) => {
                self.phase = Phase::Paused;
                self.elapsed = elapsed;
                self.resumed = None;
                self.update_tray();
            }
            Message::Backend(media::Event::MicMuted(muted)) => self.mic_muted = muted,
            Message::Backend(media::Event::Resumed(elapsed)) => {
                // The recording is under way; a later failure behaves as for
                // any other recording.
                self.closed_for_start = false;
                self.phase = Phase::Recording;
                self.elapsed = elapsed;
                self.resumed = Some(Instant::now());
                self.update_tray();
            }
            Message::Backend(media::Event::Finished(path)) => {
                self.tray = None;
                self.hide_border();
                self.phase = Phase::Idle;
                self.page = Page::Home;
                self.resumed = None;
                self.clear_target();
                self.destination = None;
                self.saved = Some(path);
                return if self.closing {
                    iced::exit()
                } else {
                    Task::none()
                };
            }
            Message::Backend(media::Event::Failed(error)) => {
                eprintln!("Recording failed: {error}");
                self.tray = None;
                self.hide_border();
                self.phase = Phase::Idle;
                self.page = Page::Home;
                self.pending_start = false;
                self.resumed = None;
                self.clear_target();
                self.error = Some(error);
                // A close request must not discard a recovery/error message.
                self.closing = false;
                // The popup was closed to keep it out of a recording that
                // never began: bring it back, or the failure is invisible.
                self.countdown_ends = None;
                self.release_when_started = false;
                self.encoder_started = false;
                if self.closed_for_start {
                    self.closed_for_start = false;
                    return self.reopen_popup();
                }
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
            // The status area's menu is the popup's buttons by another route.
            Message::Tray(action) => {
                let message = match action {
                    tray::Action::Pause => Message::Pause,
                    tray::Action::Resume => Message::Resume,
                    tray::Action::Stop => Message::Stop,
                    tray::Action::Open => Message::TrayOpen,
                };
                return self.update(message);
            }
            Message::TrayOpen if !self.standalone && self.popup.is_none() => {
                return self.open_popup();
            }
            Message::TrayOpen => (),
            Message::ToggleMic if self.phase == Phase::Recording && self.has_microphone() => {
                // The phase stays as it is; the backend confirms the new state.
                if let Some(controller) = &self.controller
                    && let Err(error) =
                        controller.send(media::Command::SetMicMuted(!self.mic_muted))
                {
                    self.error = Some(error.to_string());
                }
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
            Message::LinkOpened => (),
            // The timer advances once a second; so does the status area's.
            Message::Tick => self.update_tray(),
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

    /// Whether a microphone is among the selected sources: only then is
    /// there something to mute. System audio alone is never muted.
    fn has_microphone(&self) -> bool {
        self.sources
            .iter()
            .any(|source| !source.output && self.selected_audio.contains(&source.name))
    }

    fn can_start(&self) -> bool {
        self.can_begin() && self.source.is_some() && self.crop.is_some()
    }

    fn take_pending_start(&mut self) -> bool {
        let pending = self.pending_start;
        self.pending_start = false;
        pending && self.can_start()
    }

    /// A ready-to-use destination in the save folder with a timestamped
    /// name, bumped past any existing file: recordings never overwrite
    /// anything.
    fn auto_destination(&self) -> PathBuf {
        settings::automatic_destination(self.folder.as_deref())
    }

    /// The settings that persist, as the applet holds them.
    fn settings(&self) -> Settings {
        let mut audio: Vec<String> = self.selected_audio.iter().cloned().collect();
        audio.sort();
        Settings {
            mode: self.mode,
            audio,
            folder: self.folder.clone(),
            quality: self.quality,
            countdown: self.countdown,
        }
    }

    /// Saves the settings on a worker thread. Saving is best-effort: a
    /// failure is reported in the log and nothing else changes.
    fn persist(&self) -> Task {
        let settings = self.settings();
        cosmic::task::future(async move {
            let _ = tokio::task::spawn_blocking(move || settings::save(&settings)).await;
            Message::Saved
        })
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
            // The direct command, as for the border. Routed as a
            // `cosmic::Action::Surface` message instead, the destroy never
            // reached the compositor: the full-screen picker stayed mapped
            // with exclusive keyboard and its input region, a desktop nobody
            // could click for the rest of the session.
            iced::platform_specific::shell::commands::layer_surface::destroy_layer_surface(id)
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
                let Some(grant) = portal::select(mode).await? else {
                    return anyhow::Ok(None);
                };
                let capture = grant.capture;
                let opened = tokio::task::spawn_blocking(move || media::open(capture)).await??;
                anyhow::Ok(Some((Arc::new(opened.0), opened.1)))
            }
            .await;
            Message::TargetReady(result.map_err(|error| format!("{error:#}")))
        })
    }

    /// Everything the recorder needs for the recording that is starting.
    fn recording_request(&self) -> StartRequest {
        let selected = |name: &String| self.selected_audio.contains(name);
        let request_audio = self
            .sources
            .iter()
            .filter(|source| selected(&source.name))
            .map(|source| source.name.clone())
            .collect();
        // Mix at the rate the selected devices actually run at; the
        // server default (and a sane fallback) covers the rest.
        let sample_rate = self
            .sources
            .iter()
            .filter(|source| selected(&source.name))
            .find_map(|source| source.rate)
            .unwrap_or(48000);
        StartRequest {
            source: self
                .source
                .clone()
                .expect("recording starts only after a capture source is open"),
            destination: match &self.destination {
                Some(path) => path.clone(),
                None => self.auto_destination(),
            },
            audio: request_audio,
            crop: self
                .crop
                .expect("recording starts only after a crop is chosen"),
            sample_rate,
            quality: self.quality,
        }
    }

    /// Hands a request to the recorder, held (for a countdown) or recording.
    fn dispatch(&mut self, request: StartRequest, hold: bool, phase: Phase) -> Task {
        self.send(
            media::Command::Start {
                source: request.source,
                destination: request.destination,
                audio: request.audio,
                crop: request.crop,
                sample_rate: request.sample_rate,
                quality: request.quality,
                hold,
            },
            phase,
        )
    }

    /// Starts a recording, after a countdown when one applies.
    ///
    /// This app's own surfaces must not be in the recording. A countdown
    /// shows in the popup while the encoder starts behind it, held: nothing
    /// is written until the countdown ends and the popup has closed. Without
    /// a countdown the popup closes first and the encoder starts once its
    /// dismissal animation is over.
    fn start_recording(&mut self, countdown: bool) -> Task {
        let request = self.recording_request();
        self.error = None;
        self.saved = None;
        // Otherwise the timer shows the previous recording's total
        // while the encoder chain is being probed.
        self.elapsed = Duration::ZERO;
        self.resumed = None;
        self.mic_muted = false;
        self.encoder_started = false;
        self.release_when_started = false;
        if countdown {
            self.countdown_ends = Some(Instant::now() + COUNTDOWN);
            self.dispatch(request, true, Phase::Countdown)
        } else {
            self.countdown_ends = None;
            self.closed_for_start = true;
            self.phase = Phase::Starting;
            self.close_foreground()
                .chain(cosmic::task::future(async move {
                    tokio::time::sleep(DISMISSAL).await;
                    Message::BeginNow(request)
                }))
        }
    }

    /// Brings the status-area indicator up to date: the timer, and whether
    /// the recording is paused.
    fn update_tray(&self) {
        if let Some(tray) = &self.tray {
            tray.update(tray::State {
                elapsed: self.recording_time(),
                paused: matches!(self.phase, Phase::Pausing | Phase::Paused),
            });
        }
    }

    /// The recording's length so far, pauses left out.
    fn recording_time(&self) -> Duration {
        self.elapsed
            + self
                .resumed
                .map(|instant| instant.elapsed())
                .unwrap_or_default()
    }

    /// Shows the click-through border around the region being recorded.
    ///
    /// In a process of its own, on its own Wayland connection: on the one
    /// this applet shares with the panel, the compositor hands a full-screen
    /// layer surface the pointer and the keyboard whatever its input region,
    /// and the desktop is frozen for the whole recording (`border_process`).
    fn show_border(&mut self) {
        let frame = self.crop.zip(
            self.snapshot
                .as_ref()
                .map(|snapshot| (snapshot.width, snapshot.height)),
        );
        if self.standalone || self.mode != Mode::Region || self.closing || self.border.is_some() {
            return;
        }
        // Without a region there is nothing to outline.
        let Some((crop, stream)) = frame else {
            return;
        };
        let color: iced::Color = cosmic::theme::active().cosmic().accent_color().into();
        let component = |value: f32| u32::from((value.clamp(0.0, 1.0) * 255.0).round() as u8);
        let border = border_process::Border {
            crop,
            stream,
            accent: (component(color.r) << 16) | (component(color.g) << 8) | component(color.b),
        };
        let Ok(exe) = std::env::current_exe() else {
            eprintln!("Border: cannot find this executable to draw it.");
            return;
        };
        match std::process::Command::new(exe)
            .arg("--border")
            .arg(border.arguments())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => self.border = Some(child),
            Err(error) => eprintln!("Border: cannot start the border process: {error}"),
        }
    }

    /// Removes the border. It lives exactly as long as the recording.
    fn hide_border(&mut self) {
        if let Some(mut child) = self.border.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Closes the popup and the shortcut card ahead of a recording.
    fn close_for_start(&mut self) -> Task {
        self.closed_for_start = true;
        self.close_foreground()
    }

    /// Opens a held recording: the countdown is over and the popup is gone.
    fn release(&mut self) -> Task {
        self.phase = Phase::Countdown;
        self.send(media::Command::Resume, Phase::Resuming)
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
        // A layer surface stretched over all four edges is configured once,
        // at the output's size, and never resized again. That one configure
        // is reported as `Opened`, so listening for `Resized` alone never
        // learns the size: the border drew nothing and kept its input.
        iced::Event::Window(window::Event::Opened { size, .. })
        | iced::Event::Window(window::Event::Resized(size)) => {
            Some(Message::ShortcutSized(id, size))
        }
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

    /// iced reports a layer surface's one and only configure as `Opened`.
    /// Missing it left the border unsized: drawn nothing, took all input.
    #[test]
    fn a_layer_surface_is_sized_by_its_first_configure_as_well_as_by_a_resize() {
        let id = window::Id::unique();
        let size = iced::Size::new(2752.0, 1152.0);
        let opened = shortcut_surface_event(
            iced::Event::Window(window::Event::Opened {
                size,
                position: Default::default(),
            }),
            iced::event::Status::Ignored,
            id,
        );
        assert!(
            matches!(
                opened,
                Some(Message::ShortcutSized(got, got_size)) if got == id && got_size == size
            ),
            "{opened:?}"
        );
        let resized = shortcut_surface_event(
            iced::Event::Window(window::Event::Resized(size)),
            iced::event::Status::Ignored,
            id,
        );
        assert!(
            matches!(
                resized,
                Some(Message::ShortcutSized(got, got_size)) if got == id && got_size == size
            ),
            "{resized:?}"
        );
    }
}
