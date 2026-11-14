use std::fmt;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::Session;
use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Screen,
    Window,
    Region,
}

impl Mode {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Screen => "Full screen",
            Self::Window => "Window",
            Self::Region => "Screen portion",
        }
    }
}

pub struct Capture {
    pub node: u32,
    proxy: Screencast,
    session: Option<Session<Screencast>>,
    runtime: tokio::runtime::Handle,
}

impl Capture {
    /// One PipeWire protocol connection per capture; called only from blocking
    /// media workers. xdg-desktop-portal-cosmic permits exactly one per
    /// session, so media::open must be the only caller.
    pub fn open_remote(&self) -> Result<OwnedFd> {
        let session = self
            .session
            .as_ref()
            .context("Capture session has closed")?;
        Ok(self.runtime.block_on(
            self.proxy
                .open_pipe_wire_remote(session, Default::default()),
        )?)
    }
}

impl fmt::Debug for Capture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Capture")
            .field("node", &self.node)
            .finish_non_exhaustive()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            self.runtime.spawn(async move {
                if let Err(error) = session.close().await {
                    eprintln!("Could not close capture portal: {error}");
                }
            });
        }
    }
}

fn cancelled(error: &ashpd::Error) -> bool {
    matches!(
        error,
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)
    )
}

pub async fn select(mode: Mode) -> Result<Option<Arc<Capture>>> {
    let proxy = Screencast::new()
        .await
        .context("Cannot open the screen capture portal. Install xdg-desktop-portal-cosmic.")?;
    let source_type = if mode == Mode::Window {
        SourceType::Window
    } else {
        SourceType::Monitor
    };
    if !proxy.available_source_types().await?.contains(source_type) {
        bail!(
            "The desktop portal does not support {} capture.",
            mode.label().to_lowercase()
        );
    }
    let session = proxy.create_session(Default::default()).await?;
    let result: Result<u32> = async {
        let cursors = proxy.available_cursor_modes().await?;
        let cursor = if cursors.contains(CursorMode::Embedded) {
            CursorMode::Embedded
        } else {
            CursorMode::Hidden
        };
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_sources(Some(source_type.into()))
                    .set_cursor_mode(cursor)
                    .set_multiple(false) // One display or window per recording.
                    .set_persist_mode(PersistMode::DoNot),
            )
            .await?
            .response()?;
        let response = proxy
            .start(&session, None, Default::default())
            .await?
            .response()?;
        let stream = response
            .streams()
            .first()
            .context("No screen or window was selected")?;
        Ok(stream.pipe_wire_node_id())
    }
    .await;
    match result {
        Ok(node) => Ok(Some(Arc::new(Capture {
            node,
            proxy,
            session: Some(session),
            runtime: tokio::runtime::Handle::current(),
        }))),
        Err(error) => {
            let _ = session.close().await;
            if error.downcast_ref::<ashpd::Error>().is_some_and(cancelled) {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}

pub fn validate_destination(path: &std::path::Path) -> Result<()> {
    if path.exists() {
        bail!(
            "That file already exists. Choose a new filename; existing recordings are never overwritten."
        );
    }
    if !path.is_absolute() || !path.parent().is_some_and(|parent| parent.is_dir()) {
        bail!(
            "The recording folder does not exist. Choose an existing folder and a filename without slashes."
        );
    }
    Ok(())
}

pub async fn choose_file() -> Result<Option<PathBuf>> {
    let name = format!(
        "Clippy Cord {}.mp4",
        chrono::Local::now().format("%Y-%m-%d %H-%M-%S")
    );
    let response = match SelectedFiles::save_file()
        .title("Save recording")
        .accept_label("Use this file")
        .current_name(name.as_str())
        .modal(true)
        .filter(FileFilter::new("MP4 video (.mp4)").glob("*.mp4"))
        .filter(FileFilter::new("Matroska video (.mkv)").glob("*.mkv"))
        .send()
        .await
    {
        Ok(request) => request.response(),
        Err(error) if cancelled(&error) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    match response {
        Ok(files) => {
            let uri = files
                .uris()
                .first()
                .context("No recording file was chosen")?;
            let mut path = url::Url::parse(uri.as_str())?
                .to_file_path()
                .map_err(|_| anyhow::anyhow!("Choose a local file for the recording."))?;
            if path.extension().is_none() {
                path.set_extension("mp4");
            }
            if !path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mkv")
            }) {
                bail!(
                    "Recordings use MP4 (.mp4) or Matroska (.mkv). Choose a filename ending in one of those."
                );
            }
            validate_destination(&path)?;
            Ok(Some(path))
        }
        Err(error) if cancelled(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}
