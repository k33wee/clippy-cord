//! Session-bus toggle for `cosmic-applet-clippy-cord --toggle`.
//!
//! The running applet owns the name. A short-lived shortcut process calls
//! `Toggle` and exits, so the applet waits on D-Bus instead of polling.

use std::hash::{Hash, Hasher};

use crate::app::Message;
use cosmic::iced::Subscription;
use cosmic::iced::futures::channel::mpsc;
use cosmic::iced::stream::channel;

pub const BUS_NAME: &str = "io.github.k33wee.ClippyCord";
pub const OBJECT_PATH: &str = "/io/github/k33wee/ClippyCord";
pub const INTERFACE_NAME: &str = "io.github.k33wee.ClippyCord";
const BUS_NAME_ENV: &str = "CLIPPY_CORD_BUS_NAME";

pub fn send_toggle() -> std::io::Result<()> {
    let connection = zbus::blocking::Connection::session().map_err(dbus_io_error)?;
    let proxy = zbus::blocking::Proxy::new(&connection, bus_name(), OBJECT_PATH, INTERFACE_NAME)
        .map_err(dbus_io_error)?;
    proxy.call_method("Toggle", &()).map_err(dbus_io_error)?;
    Ok(())
}

#[derive(Clone)]
struct ToggleService {
    output: mpsc::Sender<Message>,
}

#[zbus::interface(name = "io.github.k33wee.ClippyCord")]
impl ToggleService {
    async fn toggle(&self) {
        use cosmic::iced::futures::SinkExt;

        let mut output = self.output.clone();
        let _ = output.send(Message::ToggleViaIpc).await;
    }
}

struct ToggleWatcher;

impl Hash for ToggleWatcher {
    fn hash<H: Hasher>(&self, state: &mut H) {
        "clippy-cord-dbus-toggle".hash(state);
    }
}

pub fn toggle_watcher() -> Subscription<Message> {
    Subscription::run_with(ToggleWatcher, |_| {
        channel(1, |output: mpsc::Sender<Message>| async move {
            let connection = zbus::connection::Builder::session()
                .and_then(|builder| builder.name(bus_name()))
                .and_then(|builder| builder.serve_at(OBJECT_PATH, ToggleService { output }));
            match connection {
                Ok(builder) => match builder.build().await {
                    // The connection has to stay alive; dropping it releases the bus name.
                    Ok(_connection) => futures_util::future::pending::<()>().await,
                    Err(error) => {
                        eprintln!("Failed to start the Clippy Cord shortcut service: {error}");
                        futures_util::future::pending::<()>().await;
                    }
                },
                Err(error) => {
                    eprintln!("Failed to configure the Clippy Cord shortcut service: {error}");
                    futures_util::future::pending::<()>().await;
                }
            }
        })
    })
}

fn bus_name() -> String {
    std::env::var(BUS_NAME_ENV)
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| BUS_NAME.to_owned())
}

fn dbus_io_error(error: zbus::Error) -> std::io::Error {
    std::io::Error::other(error)
}

#[cfg(test)]
mod tests {
    use super::{BUS_NAME, INTERFACE_NAME, OBJECT_PATH};

    #[test]
    fn shortcut_bus_name_is_a_stable_well_known_name() {
        assert_eq!(BUS_NAME, INTERFACE_NAME);
        assert!(OBJECT_PATH.starts_with('/'));
        assert!(!BUS_NAME.contains('-'));
        assert!(!OBJECT_PATH.contains('-'));
    }
}
