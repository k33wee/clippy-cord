//! The status-area (tray) recording indicator.
//!
//! While a recording runs, the applet serves a `StatusNotifierItem` with a
//! `DBusMenu` on the session bus: a red dot (amber bars while paused), and a
//! menu with the live timer, Pause/Resume and Stop. It exists exactly as long
//! as the recording, its actions are the applet's own, and the bus name goes
//! away with the process.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cosmic::iced::Subscription;
use cosmic::iced::futures::SinkExt;
use cosmic::iced::futures::channel::mpsc;
use cosmic::iced::stream::channel;
use zbus::zvariant::{Array, Dict, ObjectPath, OwnedValue, Signature, Str, Structure, Value};

/// Something the user asked for from the status area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The icon itself was activated: open the recorder.
    Open,
    Pause,
    Resume,
    Stop,
}

/// What the indicator shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub elapsed: Duration,
    pub paused: bool,
}

pub const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";
pub const MENU_INTERFACE: &str = "com.canonical.dbusmenu";
const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";
/// The watchers that accept a registration, best known first.
const WATCHERS: [&str; 3] = [
    "org.kde.StatusNotifierWatcher",
    "org.x.StatusNotifierWatcher",
    "com.system76.CosmicStatusNotifierWatcher",
];

// Menu item ids.
const ROOT: i32 = 0;
const TIMER: i32 = 1;
const TOGGLE: i32 = 2;
const STOP: i32 = 3;

/// One menu item, as plain data.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    id: i32,
    label: String,
    /// A display-only row is shown but cannot be activated.
    enabled: bool,
}

/// `mm:ss`, or `h:mm:ss` from an hour on.
#[must_use]
pub fn clock(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

/// The menu row with the timer.
#[must_use]
pub fn timer_label(state: State) -> String {
    format!(
        "{} {}",
        if state.paused { "Paused" } else { "Recording" },
        clock(state.elapsed)
    )
}

/// The pause/resume row names what pressing it will do.
#[must_use]
pub fn toggle_label(paused: bool) -> &'static str {
    if paused { "Resume" } else { "Pause" }
}

/// The menu: the timer, then the two controls.
#[must_use]
fn entries(state: State) -> [Entry; 3] {
    [
        Entry {
            id: TIMER,
            label: timer_label(state),
            enabled: false,
        },
        Entry {
            id: TOGGLE,
            label: toggle_label(state.paused).to_owned(),
            enabled: true,
        },
        Entry {
            id: STOP,
            label: "Stop and save".to_owned(),
            enabled: true,
        },
    ]
}

/// What activating menu item `id` means. The timer row is display only, and
/// the root is not an item.
#[must_use]
fn action_for(id: i32, paused: bool) -> Option<Action> {
    match id {
        TOGGLE => Some(if paused {
            Action::Resume
        } else {
            Action::Pause
        }),
        STOP => Some(Action::Stop),
        _ => None,
    }
}

/// A StatusNotifierItem pixmap: width, height, and ARGB32 pixels.
pub type Pixmap = (i32, i32, Vec<u8>);

/// A pixel, as red, green, blue, alpha, each 0 to 255.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba(pub [u8; 4]);

/// The icon while recording, or paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Recording,
    Paused,
}

const RED: Rgba = Rgba([0xe8, 0x2a, 0x2a, 0xff]);
const AMBER: Rgba = Rgba([0xf5, 0xa5, 0x24, 0xff]);
const CLEAR: Rgba = Rgba([0, 0, 0, 0]);

/// The size of the icon, in pixels.
pub const ICON_SIZE: i32 = 16;

/// The icon pixel at (`x`, `y`): a filled red disc while recording, two
/// amber pause bars while paused.
#[must_use]
pub fn pixel(icon: Icon, x: i32, y: i32) -> Rgba {
    if !(0..ICON_SIZE).contains(&x) || !(0..ICON_SIZE).contains(&y) {
        return CLEAR;
    }
    let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
    match icon {
        Icon::Recording => {
            // The margin keeps it a dot rather than a square.
            let (middle, radius) = (ICON_SIZE as f32 / 2.0, ICON_SIZE as f32 / 2.0 - 1.5);
            ((x - middle).powi(2) + (y - middle).powi(2) <= radius * radius).then_some(RED)
        }
        Icon::Paused => {
            let bar = |left: f32| (left..left + 4.0).contains(&x) && (3.0..13.0).contains(&y);
            (bar(3.0) || bar(9.0)).then_some(AMBER)
        }
    }
    .unwrap_or(CLEAR)
}

/// The icon as a StatusNotifierItem pixmap: width, height, and ARGB32 pixels
/// in network byte order (as the specification requires), row by row.
#[must_use]
pub fn pixmap(icon: Icon) -> Pixmap {
    let mut bytes = Vec::with_capacity(usize::try_from(ICON_SIZE * ICON_SIZE * 4).unwrap_or(64));
    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            let Rgba([red, green, blue, alpha]) = pixel(icon, x, y);
            // A transparent pixel carries no colour.
            let (red, green, blue) = if alpha == 0 {
                (0, 0, 0)
            } else {
                (red, green, blue)
            };
            bytes.extend_from_slice(&[alpha, red, green, blue]);
        }
    }
    (ICON_SIZE, ICON_SIZE, bytes)
}

/// The signatures the menu's dictionaries and arrays are built with.
fn strings() -> Signature {
    Signature::Str
}

fn variants() -> Signature {
    Signature::Variant
}

/// A value wrapped as the protocol's `v`: the property dictionaries and the
/// children array hold their contents wrapped, and an unwrapped value is
/// refused.
fn variant(value: Value<'static>) -> Value<'static> {
    Value::Value(Box::new(value))
}

fn dict(
    entries: impl IntoIterator<Item = (&'static str, Value<'static>)>,
) -> Dict<'static, 'static> {
    let mut dict = Dict::new(&strings(), &variants());
    for (key, value) in entries {
        // The keys and signatures are fixed here, so this cannot fail; a
        // failure would be a menu with missing rows, so it is not ignored.
        dict.append(Value::from(key), variant(value))
            .expect("menu properties have the right signatures");
    }
    dict
}

/// The properties of one menu item, as the menu protocol spells them.
fn properties(entry: &Entry) -> Dict<'static, 'static> {
    dict([
        ("label", Value::from(entry.label.clone())),
        ("enabled", Value::from(entry.enabled)),
        ("visible", Value::from(true)),
    ])
}

/// One menu node: `(id, properties, children)`.
fn node(
    id: i32,
    properties: Dict<'static, 'static>,
    children: Vec<Value<'static>>,
) -> Value<'static> {
    let mut array = Array::new(&variants());
    for child in children {
        array
            .append(variant(child))
            .expect("a menu node is a valid variant");
    }
    let structure = zvariant::StructureBuilder::new()
        .append_field(Value::I32(id))
        .append_field(Value::Dict(properties))
        .append_field(Value::Array(array))
        .build();
    // The field signatures are fixed here, so this cannot fail.
    structure.map(Value::Structure).unwrap_or(Value::I32(-1))
}

/// The whole menu for a state, rooted at `ROOT`.
#[must_use]
fn layout(state: State) -> Value<'static> {
    let children = entries(state)
        .into_iter()
        .map(|entry| node(entry.id, properties(&entry), Vec::new()))
        .collect();
    node(
        ROOT,
        dict([("children-display", Value::from("submenu"))]),
        children,
    )
}

/// `(id, label)` of every item in a layout, in menu order.
#[must_use]
pub fn labels(layout: &Value<'_>) -> Vec<(i32, String)> {
    fn walk(node: &Structure<'_>, out: &mut Vec<(i32, String)>) {
        let fields = node.fields();
        let (Some(id), Some(properties), Some(children)) =
            (fields.first(), fields.get(1), fields.get(2))
        else {
            return;
        };
        let id = id.downcast_ref::<i32>().unwrap_or(-1);
        if let Ok(dict) = properties.downcast_ref::<Dict>() {
            for (key, value) in dict.iter() {
                if key
                    .downcast_ref::<Str>()
                    .is_ok_and(|key| key.as_str() == "label")
                    && let Ok(label) = value.downcast_ref::<String>()
                {
                    out.push((id, label.to_owned()));
                }
            }
        }
        // Children are variants; reading one as a structure unwraps it.
        if let Ok(children) = children.downcast_ref::<Array>() {
            for child in children.iter() {
                if let Ok(child) = child.downcast_ref::<Structure>() {
                    walk(&child, out);
                }
            }
        }
    }
    let Some(structure) = layout.downcast_ref::<Structure>().ok() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    walk(&structure, &mut out);
    out
}

/// Shared recording state, as the indicator reads it.
type Shared = Arc<Mutex<State>>;

fn read(shared: &Shared) -> State {
    *shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The indicator itself.
struct Item {
    state: Shared,
    actions: mpsc::Sender<Action>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn category(&self) -> &str {
        "SystemServices"
    }
    #[zbus(property)]
    fn id(&self) -> &str {
        "clippy-cord"
    }
    #[zbus(property)]
    fn title(&self) -> &str {
        "Clippy Cord"
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }
    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }
    // The icon is given as pixels (see pixmap), not as a theme name.
    #[zbus(property)]
    fn icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn attention_icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Vec<Pixmap> {
        Vec::new()
    }
    #[zbus(property)]
    fn overlay_icon_name(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn overlay_icon_pixmap(&self) -> Vec<Pixmap> {
        Vec::new()
    }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'_> {
        ObjectPath::from_string_unchecked(MENU_PATH.to_owned())
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<Pixmap> {
        self.icon_for(read(&self.state))
    }

    /// `icon name, icon, title, text`.
    #[zbus(property)]
    fn tool_tip(&self) -> (String, Vec<Pixmap>, String, String) {
        let state = read(&self.state);
        (
            String::new(),
            self.icon_for(state),
            "Clippy Cord".to_owned(),
            timer_label(state),
        )
    }

    async fn activate(&self, _x: i32, _y: i32) {
        self.fire(Action::Open).await;
    }

    async fn secondary_activate(&self, _x: i32, _y: i32) {
        self.fire(Action::Open).await;
    }

    async fn scroll(&self, _delta: i32, _orientation: &str) {}
}

impl Item {
    fn icon_for(&self, state: State) -> Vec<Pixmap> {
        vec![pixmap(if state.paused {
            Icon::Paused
        } else {
            Icon::Recording
        })]
    }

    async fn fire(&self, action: Action) {
        // The applet may be shutting down; then nobody is left to ask.
        let _ = self.actions.clone().send(action).await;
    }
}

/// The indicator's menu.
struct Menu {
    state: Shared,
    actions: mpsc::Sender<Action>,
    revision: AtomicU32,
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        4
    }
    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }
    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    /// The menu tree below `parent_id`.
    async fn get_layout(
        &self,
        parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> (u32, Value<'static>) {
        let state = read(&self.state);
        let revision = self.revision.load(Ordering::Acquire);
        let tree = if parent_id == ROOT {
            Some(layout(state))
        } else {
            entries(state)
                .into_iter()
                .find(|entry| entry.id == parent_id)
                .map(|entry| node(entry.id, properties(&entry), Vec::new()))
        };
        (
            revision,
            tree.unwrap_or_else(|| node(ROOT, Dict::new(&strings(), &variants()), Vec::new())),
        )
    }

    async fn get_group_properties(
        &self,
        ids: Vec<i32>,
        _property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, OwnedValue>)> {
        let state = read(&self.state);
        ids.into_iter()
            .filter_map(|id| {
                let entry = entries(state).into_iter().find(|entry| entry.id == id)?;
                let mut values = HashMap::new();
                for key in ["label", "enabled", "visible"] {
                    let name = Str::from(key);
                    if let Ok(Some(value)) = properties(&entry).get::<Str, Value>(&name)
                        && let Ok(value) = OwnedValue::try_from(value)
                    {
                        values.insert(key.to_owned(), value);
                    }
                }
                Some((id, values))
            })
            .collect()
    }

    async fn event(&self, id: i32, event_id: &str, _data: Value<'_>, _timestamp: u32) {
        // "clicked" is the activation; hover and key events are ignored.
        if event_id == "clicked"
            && let Some(action) = action_for(id, read(&self.state).paused)
        {
            let _ = self.actions.clone().send(action).await;
        }
    }

    /// Activates several items. Returns the ids that are not items at all, as
    /// the protocol asks; a display-only row is an item that does nothing.
    async fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        let state = read(&self.state);
        let mut unknown = Vec::new();
        for (id, event_id, _data, _timestamp) in events {
            if !entries(state).iter().any(|entry| entry.id == id) {
                unknown.push(id);
                continue;
            }
            if event_id == "clicked"
                && let Some(action) = action_for(id, state.paused)
            {
                let _ = self.actions.clone().send(action).await;
            }
        }
        unknown
    }

    async fn about_to_show(&self, _id: i32) -> bool {
        // The layout is always current: changes are pushed as they happen.
        false
    }

    async fn about_to_show_group(&self, _ids: Vec<i32>) -> Vec<i32> {
        Vec::new()
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn items_properties_updated(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        updated: Vec<(i32, HashMap<String, OwnedValue>)>,
        removed: Vec<(i32, String)>,
    ) -> zbus::Result<()>;
}

/// The applet's handle on the indicator: update the state, and the status
/// area hears about it.
#[derive(Clone, Debug)]
pub struct Handle {
    state: Shared,
    changed: tokio::sync::watch::Sender<State>,
}

impl Handle {
    #[must_use]
    pub fn new(state: State) -> Self {
        Self {
            state: Arc::new(Mutex::new(state)),
            changed: tokio::sync::watch::channel(state).0,
        }
    }

    /// Shows the new state in the menu and on the icon.
    pub fn update(&self, state: State) {
        *self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = state;
        self.changed.send_if_modified(|known| *known != state);
    }

    #[must_use]
    pub fn get(&self) -> State {
        read(&self.state)
    }
}

/// The item and its menu as they are served.
fn interfaces(handle: &Handle, actions: mpsc::Sender<Action>) -> (Item, Menu) {
    (
        Item {
            state: handle.state.clone(),
            actions: actions.clone(),
        },
        Menu {
            state: handle.state.clone(),
            actions,
            revision: AtomicU32::new(1),
        },
    )
}

/// Serves the item and its menu on the session bus, under the item's name.
async fn connect_session(item: Item, menu: Menu) -> zbus::Result<zbus::Connection> {
    zbus::connection::Builder::session()?
        .name(bus_name())?
        .serve_at(ITEM_PATH, item)?
        .serve_at(MENU_PATH, menu)?
        .build()
        .await
}

/// The item's bus name: unique per process, as the specification asks.
fn bus_name() -> String {
    format!("org.kde.StatusNotifierItem-{}-1", std::process::id())
}

/// Tells the status area that the menu changed: the timer text, and which
/// rows are enabled when the recording was paused or resumed.
async fn announce(connection: &zbus::Connection) -> zbus::Result<()> {
    let menu = connection
        .object_server()
        .interface::<_, Menu>(MENU_PATH)
        .await?;
    let revision = menu.get().await.revision.fetch_add(1, Ordering::AcqRel) + 1;
    let emitter = zbus::object_server::SignalEmitter::new(connection, MENU_PATH)?;
    // The labels changed (the timer, the pause row)...
    Menu::items_properties_updated(&emitter, Vec::new(), Vec::new()).await?;
    // ...and so, for a host that only reloads whole layouts, did the layout.
    Menu::layout_updated(&emitter, revision, ROOT).await
}

/// How long a watcher gets to answer a registration. A watcher that is
/// listed as activatable but never starts (no status area is running) must
/// not keep the indicator from serving.
const REGISTER_WAIT: Duration = Duration::from_secs(5);

/// Asks one status-area watcher to show the item. `false` if it is not
/// there, refuses, or does not answer in time.
async fn register_with(connection: &zbus::Connection, watcher: &'static str, name: &str) -> bool {
    let Ok(proxy) = zbus::Proxy::new(connection, watcher, "/StatusNotifierWatcher", watcher).await
    else {
        return false;
    };
    tokio::time::timeout(
        REGISTER_WAIT,
        proxy.call_method("RegisterStatusNotifierItem", &(name,)),
    )
    .await
    .is_ok_and(|result| result.is_ok())
}

/// Asks the session's status-area watcher to show the item, trying the
/// known ones. A desktop without a status area simply shows nothing.
async fn register(connection: &zbus::Connection, name: &str) -> bool {
    for watcher in WATCHERS {
        if register_with(connection, watcher, name).await {
            return true;
        }
    }
    false
}

/// Serves the indicator until the applet lets go: forwards the menu's
/// actions, and announces every state change to the status area.
///
/// `connect` builds the connection from the two interfaces: the session bus
/// in the applet, a private peer in the tests.
async fn run<F, Fut>(handle: &Handle, mut output: mpsc::Sender<Action>, connect: F)
where
    F: FnOnce(Item, Menu) -> Fut,
    Fut: std::future::Future<Output = zbus::Result<zbus::Connection>>,
{
    let (tx, mut rx) = mpsc::channel::<Action>(16);
    let (item, menu) = interfaces(handle, tx);
    let connection = match connect(item, menu).await {
        Ok(connection) => connection,
        Err(error) => {
            eprintln!("Status-area indicator unavailable: {error}");
            return;
        }
    };
    // Registration goes alongside serving, not ahead of it: a watcher that
    // never answers must not delay the menu by a moment.
    {
        let connection = connection.clone();
        tokio::spawn(async move {
            let name = bus_name();
            if register(&connection, &name).await {
                eprintln!("Status-area indicator shown as {name}.");
            } else {
                eprintln!("No status-area watcher answered; the recording indicator is not shown.");
            }
        });
    }
    let mut changes = handle.changed.subscribe();
    loop {
        tokio::select! {
            action = rx.recv() => {
                // An error means the interfaces are gone, which only
                // happens with the connection.
                let Ok(action) = action else { break };
                if output.send(action).await.is_err() {
                    break;
                }
            }
            changed = changes.changed() => {
                if changed.is_err() || announce(&connection).await.is_err() {
                    break;
                }
            }
        }
    }
}

struct TrayWatcher(Handle);

impl Hash for TrayWatcher {
    fn hash<H: Hasher>(&self, state: &mut H) {
        "clippy-cord-tray".hash(state);
    }
}

/// Serves the indicator while the subscription lives and reports its
/// actions.
///
/// The indicator runs on a thread of its own with its own runtime, so it
/// does not depend on which executor the applet happens to use. Dropping
/// the subscription stops the thread, which drops the connection and with
/// it the bus name; a crash releases it with the process.
pub fn subscription(handle: Handle) -> Subscription<Action> {
    Subscription::run_with(TrayWatcher(handle), |this| {
        let handle = this.0.clone();
        channel(16, move |mut output: mpsc::Sender<Action>| async move {
            // Dropped when this stream is, which is how the thread learns
            // that the recording indicator is over.
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let (tx, mut rx) = mpsc::channel::<Action>(16);
            let spawned = std::thread::Builder::new()
                .name("clippy-cord-tray".into())
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build();
                    let Ok(runtime) = runtime else {
                        eprintln!("Status-area indicator unavailable: no runtime.");
                        return;
                    };
                    runtime.block_on(async move {
                        // Whichever ends first: the indicator, or the applet
                        // letting go of it.
                        tokio::select! {
                            _ = run(&handle, tx, connect_session) => {}
                            _ = stopped => {}
                        }
                    });
                });
            if spawned.is_err() {
                eprintln!("Status-area indicator unavailable: its thread could not start.");
                return;
            }
            // Forward the indicator's actions until it is gone.
            while let Ok(action) = rx.recv().await {
                if output.send(action).await.is_err() {
                    break;
                }
            }
            drop(stop);
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::futures::StreamExt;
    use zbus::zvariant::OwnedObjectPath;

    fn state(seconds: u64, paused: bool) -> State {
        State {
            elapsed: Duration::from_secs(seconds),
            paused,
        }
    }

    #[test]
    fn the_clock_reads_like_the_popup_timer() {
        assert_eq!(clock(Duration::ZERO), "00:00");
        assert_eq!(clock(Duration::from_secs(65)), "01:05");
        assert_eq!(clock(Duration::from_secs(3599)), "59:59");
        assert_eq!(clock(Duration::from_secs(3661)), "1:01:01");
    }

    #[test]
    fn the_menu_names_what_is_happening_and_what_the_rows_do() {
        assert_eq!(timer_label(state(65, false)), "Recording 01:05");
        assert_eq!(timer_label(state(65, true)), "Paused 01:05");
        assert_eq!(toggle_label(false), "Pause");
        assert_eq!(toggle_label(true), "Resume");
        // The root has no label of its own; only the rows are listed.
        let recording = labels(&layout(state(65, false)));
        assert_eq!(
            recording,
            [
                (TIMER, "Recording 01:05".to_owned()),
                (TOGGLE, "Pause".to_owned()),
                (STOP, "Stop and save".to_owned())
            ]
        );
        let paused = labels(&layout(state(65, true)));
        assert_eq!(paused[0].1, "Paused 01:05");
        assert_eq!(paused[1].1, "Resume");
        // The timer row is not a control; the others are.
        assert_eq!(action_for(TIMER, false), None);
        assert_eq!(action_for(ROOT, false), None);
        assert_eq!(action_for(99, true), None);
        assert_eq!(action_for(TOGGLE, false), Some(Action::Pause));
        assert_eq!(action_for(TOGGLE, true), Some(Action::Resume));
        assert_eq!(action_for(STOP, true), Some(Action::Stop));
    }

    #[test]
    fn the_layout_tree_is_shaped_as_the_menu_protocol_expects() {
        let layout = layout(state(5, false));
        let structure = layout
            .downcast_ref::<Structure>()
            .expect("a node is a structure");
        let fields = structure.fields();
        assert_eq!(fields.len(), 3, "(id, properties, children)");
        assert_eq!(fields[0].downcast_ref::<i32>(), Ok(ROOT));
        assert!(fields[1].downcast_ref::<Dict>().is_ok());
        let children = fields[2]
            .downcast_ref::<Array>()
            .expect("children are an array");
        assert_eq!(children.len(), 3);
        // Each child is a variant holding a node, not a bare node.
        for child in children.iter() {
            assert!(
                matches!(child, Value::Value(inner) if matches!(**inner, Value::Structure(_))),
                "{child:?} is not a variant holding a node"
            );
        }
        assert_eq!(layout.value_signature(), "(ia{sv}av)");
    }

    #[test]
    fn the_icons_are_a_red_dot_and_amber_pause_bars() {
        let (width, height, recording) = pixmap(Icon::Recording);
        assert_eq!((width, height), (ICON_SIZE, ICON_SIZE));
        assert_eq!(
            recording.len(),
            usize::try_from(ICON_SIZE * ICON_SIZE * 4).unwrap()
        );
        let at = |bytes: &[u8], x: i32, y: i32| {
            let index = usize::try_from((y * ICON_SIZE + x) * 4).unwrap();
            Rgba([
                bytes[index + 1],
                bytes[index + 2],
                bytes[index + 3],
                bytes[index],
            ])
        };
        // ARGB, alpha first: a transparent pixel is all zero, and the middle
        // pixel (8, 8), at byte (8 * 16 + 8) * 4, is the opaque red disc.
        assert_eq!(recording[0..4], [0, 0, 0, 0]);
        assert_eq!(recording[288..292], [0xff, 0xe8, 0x2a, 0x2a]);
        assert_eq!(at(&recording, 8, 8), RED);
        assert_eq!(at(&recording, 0, 0), CLEAR, "the corner is transparent");
        assert_eq!(at(&recording, 0, 8), CLEAR, "the margin keeps it a dot");
        let (_, _, paused) = pixmap(Icon::Paused);
        assert_eq!(at(&paused, 4, 8), AMBER, "inside the left bar");
        assert_eq!(at(&paused, 10, 8), AMBER, "inside the right bar");
        assert_eq!(at(&paused, 8, 8), CLEAR, "between the bars");
        assert_eq!(at(&paused, 4, 1), CLEAR, "above the bars");
        // Every pixel is fully on or fully off, and nothing outside is drawn.
        for icon in [Icon::Recording, Icon::Paused] {
            for y in -2..ICON_SIZE + 2 {
                for x in -2..ICON_SIZE + 2 {
                    let Rgba([_, _, _, alpha]) = pixel(icon, x, y);
                    assert!(alpha == 0 || alpha == 255);
                }
            }
            assert_eq!(pixel(icon, -1, 4), CLEAR);
            assert_eq!(pixel(icon, ICON_SIZE, 4), CLEAR);
        }
        // Both icons have a visible mark, and it is the only colour there.
        for (icon, colour) in [(Icon::Recording, RED), (Icon::Paused, AMBER)] {
            let lit: Vec<Rgba> = (0..ICON_SIZE)
                .flat_map(|y| (0..ICON_SIZE).map(move |x| pixel(icon, x, y)))
                .filter(|pixel| *pixel != CLEAR)
                .collect();
            assert!(lit.len() > 20, "{icon:?} is nearly empty");
            assert!(lit.iter().all(|pixel| *pixel == colour));
        }
    }

    #[test]
    fn the_handle_shares_its_state() {
        let handle = Handle::new(State::default());
        assert_eq!(handle.get(), State::default());
        handle.update(state(7, true));
        assert_eq!(handle.get(), state(7, true));
    }

    #[test]
    fn the_bus_name_is_unique_per_process_as_the_specification_asks() {
        assert_eq!(
            bus_name(),
            format!("org.kde.StatusNotifierItem-{}-1", std::process::id())
        );
        // The watchers are tried best known first.
        assert_eq!(WATCHERS[0], "org.kde.StatusNotifierWatcher");
        assert!(
            WATCHERS
                .iter()
                .all(|watcher| watcher.ends_with("StatusNotifierWatcher"))
        );
    }

    async fn served(state: State) -> (zbus::Connection, mpsc::Receiver<Action>) {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let handle = Handle::new(state);
        let (tx, rx) = mpsc::channel(16);
        let server = zbus::connection::Builder::async_io_unix_stream(a)
            .p2p()
            .server(zbus::Guid::generate())
            .unwrap()
            .serve_at(
                ITEM_PATH,
                Item {
                    state: handle.state.clone(),
                    actions: tx.clone(),
                },
            )
            .unwrap()
            .serve_at(
                MENU_PATH,
                Menu {
                    state: handle.state.clone(),
                    actions: tx,
                    revision: AtomicU32::new(1),
                },
            )
            .unwrap();
        let client = zbus::connection::Builder::async_io_unix_stream(b).p2p();
        // Both ends have to be built together: each waits for the other's
        // greeting.
        let (server, client) = futures_util::join!(server.build(), client.build());
        let (server, client) = (server.unwrap(), client.unwrap());
        // Both ends outlive the caller's use of the client.
        std::mem::forget(handle);
        std::mem::forget(server);
        (client, rx)
    }

    /// The next action sent by the indicator, if any.
    fn next(actions: &mut mpsc::Receiver<Action>) -> Option<Action> {
        actions.try_recv().ok()
    }

    /// Whether the indicator has sent nothing.
    fn drained(actions: &mut mpsc::Receiver<Action>) -> bool {
        actions.try_recv().is_err()
    }

    /// A method call on a private, serverless connection: no destination, as
    /// between two direct peers.
    async fn call<B: serde::Serialize + zvariant::DynamicType>(
        client: &zbus::Connection,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
    ) -> zbus::Message {
        // Spelled with the method's own name: `Connection` also has a
        // destination-less helper of the same name with a different shape.
        zbus::Connection::call_method(
            client,
            Option::<zbus::names::BusName>::None,
            path,
            Some(interface),
            method,
            body,
        )
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {error}"))
    }

    async fn property<T>(client: &zbus::Connection, path: &str, interface: &str, name: &str) -> T
    where
        T: for<'a> TryFrom<zvariant::Value<'a>, Error = zvariant::Error>,
    {
        // Properties are read the way every D-Bus client reads them.
        let reply = call(
            client,
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            &(interface, name),
        )
        .await;
        let value: zvariant::OwnedValue = reply.body().deserialize().unwrap();
        T::try_from(Value::clone(&value))
            .unwrap_or_else(|error| panic!("{name}: {} ({error:?})", stringify!(T)))
    }

    /// What a `GetLayout` reply holds: the revision, and the menu tree.
    async fn layout_of(client: &zbus::Connection, parent: i32) -> (u32, zvariant::OwnedValue) {
        let reply = call(
            client,
            MENU_PATH,
            MENU_INTERFACE,
            "GetLayout",
            &(parent, -1i32, Vec::<String>::new()),
        )
        .await;
        reply.body().deserialize().unwrap()
    }

    async fn click(client: &zbus::Connection, id: i32, event: &str) {
        call(
            client,
            MENU_PATH,
            MENU_INTERFACE,
            "Event",
            &(id, event, Value::U8(0), 0u32),
        )
        .await;
    }

    #[tokio::test]
    async fn the_item_answers_like_a_status_notifier_item() {
        let (client, mut actions) = served(state(65, false)).await;
        let title: String = property(&client, ITEM_PATH, ITEM_INTERFACE, "Title").await;
        assert_eq!(title, "Clippy Cord");
        let status: String = property(&client, ITEM_PATH, ITEM_INTERFACE, "Status").await;
        assert_eq!(status, "Active");
        let menu: OwnedObjectPath = property(&client, ITEM_PATH, ITEM_INTERFACE, "Menu").await;
        assert_eq!(menu.as_str(), MENU_PATH);
        let icons: Vec<Pixmap> = property(&client, ITEM_PATH, ITEM_INTERFACE, "IconPixmap").await;
        assert_eq!(icons, [pixmap(Icon::Recording)]);
        let (_, icon, _, tip): (String, Vec<Pixmap>, String, String) =
            property(&client, ITEM_PATH, ITEM_INTERFACE, "ToolTip").await;
        assert_eq!(tip, "Recording 01:05");
        assert_eq!(icon, [pixmap(Icon::Recording)]);
        // The item carries its menu itself, so it is not "just a menu".
        let is_menu: bool = property(&client, ITEM_PATH, ITEM_INTERFACE, "ItemIsMenu").await;
        assert!(!is_menu);
        // Activating the icon opens the recorder.
        call(
            &client,
            ITEM_PATH,
            ITEM_INTERFACE,
            "Activate",
            &(0i32, 0i32),
        )
        .await;
        assert_eq!(next(&mut actions), Some(Action::Open));
    }

    #[tokio::test]
    async fn the_menu_answers_like_a_dbus_menu() {
        let (client, mut actions) = served(state(30, false)).await;
        let version: u32 = property(&client, MENU_PATH, MENU_INTERFACE, "Version").await;
        assert_eq!(version, 4);
        let (revision, tree) = layout_of(&client, ROOT).await;
        assert_eq!(revision, 1);
        assert_eq!(
            labels(&tree),
            [
                (TIMER, "Recording 00:30".to_owned()),
                (TOGGLE, "Pause".to_owned()),
                (STOP, "Stop and save".to_owned())
            ]
        );
        // A single item comes back on its own.
        let (_, item) = layout_of(&client, TOGGLE).await;
        assert_eq!(labels(&item), [(TOGGLE, "Pause".to_owned())]);
        // A host may ask for the rows' properties in one go.
        let group: Vec<(i32, HashMap<String, OwnedValue>)> = call(
            &client,
            MENU_PATH,
            MENU_INTERFACE,
            "GetGroupProperties",
            &(vec![TIMER, 99], Vec::<String>::new()),
        )
        .await
        .body()
        .deserialize()
        .unwrap();
        assert_eq!(group.len(), 1, "an unknown id is left out");
        assert_eq!(group[0].0, TIMER);
        let names: Vec<&str> = group[0].1.keys().map(String::as_str).collect();
        assert!(
            names.contains(&"label") && names.contains(&"enabled"),
            "{names:?}"
        );

        // Hovering is not activating, and the timer row is not a control.
        click(&client, TOGGLE, "hover").await;
        click(&client, TIMER, "clicked").await;
        assert!(drained(&mut actions), "nothing should have been sent");
        // The rows act exactly like the popup's buttons.
        click(&client, TOGGLE, "clicked").await;
        assert_eq!(next(&mut actions), Some(Action::Pause));
        click(&client, STOP, "clicked").await;
        assert_eq!(next(&mut actions), Some(Action::Stop));
        // Several at once; ids that are not controls are reported back.
        let event = |id: i32| {
            (
                id,
                "clicked".to_owned(),
                OwnedValue::try_from(Value::U8(0)).unwrap(),
                0u32,
            )
        };
        let refused: Vec<i32> = call(
            &client,
            MENU_PATH,
            MENU_INTERFACE,
            "EventGroup",
            &(vec![event(TOGGLE), event(TIMER), event(77)],),
        )
        .await
        .body()
        .deserialize()
        .unwrap();
        assert_eq!(refused, [77]);
        assert_eq!(next(&mut actions), Some(Action::Pause));
        assert!(drained(&mut actions), "nothing more was sent");
        // Nothing is recomputed when the menu opens.
        let reload: bool = call(&client, MENU_PATH, MENU_INTERFACE, "AboutToShow", &(ROOT,))
            .await
            .body()
            .deserialize()
            .unwrap();
        assert!(!reload);
    }

    #[tokio::test]
    async fn a_paused_recording_is_shown_and_acted_on_as_such() {
        let (client, mut actions) = served(state(65, true)).await;
        let icons: Vec<Pixmap> = property(&client, ITEM_PATH, ITEM_INTERFACE, "IconPixmap").await;
        assert_eq!(icons, [pixmap(Icon::Paused)]);
        let (_, _, _, tip): (String, Vec<Pixmap>, String, String) =
            property(&client, ITEM_PATH, ITEM_INTERFACE, "ToolTip").await;
        assert_eq!(tip, "Paused 01:05");
        let (_, tree) = layout_of(&client, ROOT).await;
        assert_eq!(
            labels(&tree),
            [
                (TIMER, "Paused 01:05".to_owned()),
                (TOGGLE, "Resume".to_owned()),
                (STOP, "Stop and save".to_owned())
            ]
        );
        click(&client, TOGGLE, "clicked").await;
        assert_eq!(next(&mut actions), Some(Action::Resume));
    }

    /// Serves the indicator on this session's real bus and asks its
    /// status-area watcher to show it.
    /// Run: cargo test registers_with_the_sessions -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "needs a session bus with a status-area watcher"]
    async fn the_indicator_registers_with_the_sessions_status_area() {
        let handle = Handle::new(State::default());
        let (tx, _actions) = mpsc::channel(16);
        let (item, menu) = interfaces(&handle, tx);
        let connection = connect_session(item, menu).await.unwrap();
        assert!(
            register(&connection, &bus_name()).await,
            "no status-area watcher accepted the indicator"
        );
        // The watcher lists it among the items it shows.
        let mut listed = false;
        for watcher in WATCHERS {
            let Ok(proxy) =
                zbus::Proxy::new(&connection, watcher, "/StatusNotifierWatcher", watcher).await
            else {
                continue;
            };
            let items: Vec<String> = proxy
                .get_property("RegisteredStatusNotifierItems")
                .await
                .unwrap_or_default();
            eprintln!("{watcher} lists: {items:?}");
            listed |= items.iter().any(|item| item.contains(&bus_name()));
        }
        assert!(listed, "the watcher did not list {}", bus_name());
        // And the item is reachable by name on the bus, with its menu.
        let item = zbus::Proxy::new(&connection, bus_name(), ITEM_PATH, ITEM_INTERFACE)
            .await
            .unwrap();
        let title: String = item.get_property("Title").await.unwrap();
        assert_eq!(title, "Clippy Cord");
        handle.update(state(3, false));
        let menu = zbus::Proxy::new(&connection, bus_name(), MENU_PATH, MENU_INTERFACE)
            .await
            .unwrap();
        let reply = menu
            .call_method("GetLayout", &(ROOT, -1i32, Vec::<String>::new()))
            .await
            .unwrap();
        let (_, tree): (u32, zvariant::OwnedValue) = reply.body().deserialize().unwrap();
        assert_eq!(
            labels(&tree),
            [
                (TIMER, "Recording 00:03".to_owned()),
                (TOGGLE, "Pause".to_owned()),
                (STOP, "Stop and save".to_owned())
            ]
        );
    }

    /// A watcher that is listed but never answers, as on a desktop whose
    /// status area is not running, must not keep the indicator waiting.
    struct SilentWatcher;

    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl SilentWatcher {
        async fn register_status_notifier_item(&self, _service: &str) {
            std::future::pending::<()>().await;
        }
    }

    #[tokio::test]
    async fn a_watcher_that_never_answers_does_not_block_the_indicator() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let server = zbus::connection::Builder::async_io_unix_stream(a)
            .p2p()
            .server(zbus::Guid::generate())
            .unwrap()
            .serve_at("/StatusNotifierWatcher", SilentWatcher)
            .unwrap();
        let client = zbus::connection::Builder::async_io_unix_stream(b).p2p();
        let (server, client) = futures_util::join!(server.build(), client.build());
        let client = client.unwrap();
        std::mem::forget(server.unwrap());
        let started = std::time::Instant::now();
        assert!(!register_with(&client, "org.kde.StatusNotifierWatcher", "x").await);
        assert!(
            started.elapsed() < REGISTER_WAIT + Duration::from_secs(2),
            "waited {:?} for a watcher that never answers",
            started.elapsed()
        );
        // A watcher that is not there at all is answered at once.
        assert!(!register_with(&client, "org.example.Nowhere", "x").await);
    }

    /// What a status area is told when the recording changes: the menu
    /// signals, and a menu that still answers while registration is pending.
    #[tokio::test]
    async fn a_state_change_is_announced_and_the_menu_stays_responsive() {
        let handle = Handle::new(State::default());
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (actions, mut actions_out) = mpsc::channel(16);
        let serving = {
            let handle = handle.clone();
            tokio::spawn(async move {
                run(&handle, actions, |item, menu| {
                    Box::pin(async move {
                        zbus::connection::Builder::async_io_unix_stream(a)
                            .p2p()
                            .server(zbus::Guid::generate())?
                            .serve_at(ITEM_PATH, item)?
                            .serve_at(MENU_PATH, menu)?
                            .build()
                            .await
                    })
                })
                .await;
            })
        };
        let client = zbus::connection::Builder::async_io_unix_stream(b)
            .p2p()
            .build()
            .await
            .unwrap();
        let mut signals = zbus::MessageStream::from(client.clone());

        // The tick that advances the timer.
        handle.update(state(9, false));
        let announced = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let message = signals.next().await.unwrap().unwrap();
                let is_layout_updated = message
                    .header()
                    .member()
                    .is_some_and(|member| member == "LayoutUpdated");
                if is_layout_updated {
                    break message;
                }
            }
        })
        .await
        .expect("the status area was not told about the change");
        let (revision, parent): (u32, i32) = announced.body().deserialize().unwrap();
        assert_eq!((revision, parent), (2, ROOT));
        // The menu serves the new state.
        let (_, tree) = layout_of(&client, ROOT).await;
        assert_eq!(labels(&tree)[0], (TIMER, "Recording 00:09".to_owned()));
        // ...and its actions arrive, registration or not.
        click(&client, STOP, "clicked").await;
        assert_eq!(next(&mut actions_out), Some(Action::Stop));

        // Letting go ends the serving.
        serving.abort();
    }
}
