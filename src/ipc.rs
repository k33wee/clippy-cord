//! Session-bus toggle for `cosmic-applet-clippy-cord --toggle`.
//!
//! The running applet owns the name. A short-lived shortcut process calls
//! `Toggle` and exits, so the applet waits on D-Bus instead of polling.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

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

/// Asks the running applet to stop its recording and save it. Returns
/// whether there was a recording to stop.
pub fn send_stop() -> std::io::Result<bool> {
    let connection = zbus::blocking::Connection::session().map_err(dbus_io_error)?;
    let proxy = zbus::blocking::Proxy::new(&connection, bus_name(), OBJECT_PATH, INTERFACE_NAME)
        .map_err(dbus_io_error)?;
    proxy
        .call_method("Stop", &())
        .map_err(dbus_io_error)?
        .body()
        .deserialize::<bool>()
        .map_err(|error| std::io::Error::other(error.to_string()))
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

    async fn stop(&self) -> bool {
        use cosmic::iced::futures::SinkExt;

        // Whether a recording is running is the applet's to say; it answers
        // through the same channel the shortcut uses.
        let (reply, answered) = tokio::sync::oneshot::channel();
        let reply = Arc::new(std::sync::Mutex::new(Some(reply)));
        let mut output = self.output.clone();
        if output.send(Message::StopViaIpc(reply)).await.is_err() {
            return false;
        }
        answered.await.unwrap_or(false)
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

    /// `--stop` over a private D-Bus connection: it answers whether a
    /// recording was stopped, which only the applet knows.
    #[tokio::test]
    async fn stop_answers_whether_the_applet_stopped_a_recording() {
        use super::{Message, ToggleService, mpsc};
        use std::os::unix::net::UnixStream;

        let (tx, rx) = mpsc::channel(4);
        let (a, b) = UnixStream::pair().unwrap();
        let server = zbus::connection::Builder::async_io_unix_stream(a)
            .p2p()
            .server(zbus::Guid::generate())
            .unwrap()
            .serve_at(OBJECT_PATH, ToggleService { output: tx })
            .unwrap();
        let client = zbus::connection::Builder::async_io_unix_stream(b).p2p();
        let (server, client) = futures_util::join!(server.build(), client.build());
        let client = client.unwrap();
        let call = || async {
            client
                .call_method(
                    None::<zbus::names::BusName>,
                    OBJECT_PATH,
                    Some(INTERFACE_NAME),
                    "Stop",
                    &(),
                )
                .await
                .unwrap()
                .body()
                .deserialize::<bool>()
                .unwrap()
        };

        // Nobody answering for the applet: the applet is as good as gone.
        drop(rx);
        assert!(!call().await);

        // With the applet listening, the reply is whatever it says.
        let (tx, mut rx) = mpsc::channel(4);
        let _ = server;
        let (a2, b2) = UnixStream::pair().unwrap();
        let server = zbus::connection::Builder::async_io_unix_stream(a2)
            .p2p()
            .server(zbus::Guid::generate())
            .unwrap()
            .serve_at(OBJECT_PATH, ToggleService { output: tx })
            .unwrap();
        let client2 = zbus::connection::Builder::async_io_unix_stream(b2).p2p();
        let (server2, client2) = futures_util::join!(server.build(), client2.build());
        std::mem::forget(server2);
        let answering = tokio::spawn(async move {
            // The applet's side: a recording was running, so it says so.
            while let Ok(message) = rx.recv().await {
                if let Message::StopViaIpc(reply) = message
                    && let Ok(mut reply) = reply.lock()
                    && let Some(reply) = reply.take()
                {
                    let _ = reply.send(true);
                }
            }
        });
        let stopped = client2
            .unwrap()
            .call_method(
                None::<zbus::names::BusName>,
                OBJECT_PATH,
                Some(INTERFACE_NAME),
                "Stop",
                &(),
            )
            .await
            .unwrap()
            .body()
            .deserialize::<bool>()
            .unwrap();
        assert!(stopped);
        answering.abort();
    }

    #[test]
    fn shortcut_bus_name_is_a_stable_well_known_name() {
        assert_eq!(BUS_NAME, INTERFACE_NAME);
        assert!(OBJECT_PATH.starts_with('/'));
        assert!(!BUS_NAME.contains('-'));
        assert!(!OBJECT_PATH.contains('-'));
    }
}
