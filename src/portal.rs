use std::fmt;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::Session;
use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

/// A granted capture, together with what lets the same choice be granted
/// again without the permission dialog.
pub struct Grant {
    pub capture: Arc<Capture>,
    /// The token the portal issued for this grant, if any.
    pub restore_token: Option<String>,
}

/// Which kind of thing a mode records. The permission for a display does
/// not cover a window, so each kind remembers its own grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Monitor,
    Window,
}

impl From<Mode> for Target {
    fn from(mode: Mode) -> Self {
        if mode == Mode::Window {
            Self::Window
        } else {
            Self::Monitor
        }
    }
}

impl Target {
    fn file_name(self) -> &'static str {
        match self {
            Self::Monitor => "restore-token-monitor",
            Self::Window => "restore-token-window",
        }
    }
}

/// Where the remembered grant for a mode is kept, beside the settings.
#[must_use]
pub fn token_path(config_root: &std::path::Path, mode: Mode) -> PathBuf {
    config_root
        .join("clippy-cord")
        .join(Target::from(mode).file_name())
}

fn read_token(path: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty())
}

/// Remembers the grant for a mode, best-effort: without it the next
/// recording only costs one more dialog.
fn store_token(path: &std::path::Path, token: &str) {
    let write = || -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(std::fs::write(path, token)?)
    };
    if let Err(error) = write() {
        eprintln!("Cannot remember the screen choice: {error:#}");
    }
}

/// Forgets the remembered grant for a mode. Returns whether there was one.
pub fn clear_token(path: &std::path::Path) -> bool {
    path.exists() && std::fs::remove_file(path).is_ok()
}

/// Forgets every remembered grant, so the next recording asks again.
/// Returns how many there were.
pub fn forget_tokens(config_root: &std::path::Path) -> usize {
    [Mode::Screen, Mode::Window]
        .iter()
        .filter(|mode| clear_token(&token_path(config_root, **mode)))
        .count()
}

/// Whether the next recording of `mode` can start without the dialog.
#[must_use]
pub fn has_token(config_root: Option<&std::path::Path>, mode: Mode) -> bool {
    config_root.is_some_and(|root| read_token(&token_path(root, mode)).is_some())
}

/// Whether a failed start should be tried again without the remembered
/// grant: only when one was used, and the user did not simply cancel.
#[must_use]
fn retry_without_token(used_token: bool, error: &anyhow::Error) -> bool {
    used_token && !error.downcast_ref::<ashpd::Error>().is_some_and(cancelled)
}

/// Asks for a screen or window, reusing the grant remembered for that kind
/// so the permission dialog appears once rather than on every recording.
///
/// A remembered grant can be revoked or go stale (the window was closed).
/// That is not an error for the user: the grant is forgotten and the dialog
/// is shown again.
pub async fn select(mode: Mode) -> Result<Option<Grant>> {
    let path = crate::settings::config_root().map(|root| token_path(&root, mode));
    let remembered = path.as_deref().and_then(read_token);
    let attempt = select_with(mode, remembered.as_deref()).await;
    let granted = match attempt {
        Err(error) if retry_without_token(remembered.is_some(), &error) => {
            eprintln!("The remembered screen choice was not accepted ({error}); choosing again.");
            if let Some(path) = &path {
                clear_token(path);
            }
            select_with(mode, None).await?
        }
        other => other?,
    };
    if let (Some(path), Some(token)) = (
        &path,
        granted
            .as_ref()
            .and_then(|grant| grant.restore_token.as_deref()),
    ) && !remembered.as_deref().is_some_and(|old| old == token)
    {
        store_token(path, token);
    }
    Ok(granted)
}

async fn select_with(mode: Mode, restore_token: Option<&str>) -> Result<Option<Grant>> {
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
    let result: Result<(u32, Option<String>)> = async {
        let cursors = proxy.available_cursor_modes().await?;
        let cursor = if cursors.contains(CursorMode::Embedded) {
            CursorMode::Embedded
        } else {
            CursorMode::Hidden
        };
        // ExplicitlyRevoked asks the portal for a token that restores this grant
        // on the next recording, until the user revokes it.
        let options = SelectSourcesOptions::default()
            .set_sources(Some(source_type.into()))
            .set_cursor_mode(cursor)
            .set_multiple(false) // One display or window per recording.
            .set_persist_mode(PersistMode::ExplicitlyRevoked);
        let options = match restore_token {
            Some(token) => options.set_restore_token(Some(token)),
            None => options,
        };
        proxy.select_sources(&session, options).await?.response()?;
        let response = proxy
            .start(&session, None, Default::default())
            .await?
            .response()?;
        let stream = response
            .streams()
            .first()
            .context("No screen or window was selected")?;
        Ok((
            stream.pipe_wire_node_id(),
            response.restore_token().map(ToOwned::to_owned),
        ))
    }
    .await;
    match result {
        Ok((node, restore_token)) => Ok(Some(Grant {
            capture: Arc::new(Capture {
                node,
                proxy,
                session: Some(session),
                runtime: tokio::runtime::Handle::current(),
            }),
            restore_token,
        })),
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

/// Asks for the folder that recordings with an automatic name are saved in.
pub async fn choose_folder() -> Result<Option<PathBuf>> {
    let response = match SelectedFiles::open_file()
        .title("Save recordings in")
        .accept_label("Use this folder")
        .directory(true)
        .modal(true)
        .send()
        .await
    {
        Ok(request) => request.response(),
        Err(error) if cancelled(&error) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    match response {
        Ok(files) => {
            let uri = files.uris().first().context("No folder was chosen")?;
            let path = url::Url::parse(uri.as_str())?
                .to_file_path()
                .map_err(|_| anyhow::anyhow!("Choose a local folder for recordings."))?;
            if !path.is_dir() {
                bail!("That folder is no longer there. Choose an existing folder.");
            }
            Ok(Some(path))
        }
        Err(error) if cancelled(&error) => Ok(None),
        Err(error) => Err(error.into()),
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
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_target_remembers_its_own_grant() {
        let root = std::path::Path::new("/home/me/.config");
        let monitor = token_path(root, Mode::Screen);
        assert_eq!(
            monitor,
            PathBuf::from("/home/me/.config/clippy-cord/restore-token-monitor")
        );
        // A region is drawn on a display, so it shares the display's grant.
        assert_eq!(token_path(root, Mode::Region), monitor);
        assert_eq!(
            token_path(root, Mode::Window),
            PathBuf::from("/home/me/.config/clippy-cord/restore-token-window")
        );
        assert_eq!(Target::from(Mode::Window), Target::Window);
        assert_eq!(Target::from(Mode::Region), Target::Monitor);
    }

    #[test]
    fn a_grant_is_remembered_until_it_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let screen = token_path(dir.path(), Mode::Screen);
        let window = token_path(dir.path(), Mode::Window);
        assert!(!has_token(Some(dir.path()), Mode::Screen));
        assert_eq!(forget_tokens(dir.path()), 0, "nothing to forget");
        store_token(&screen, "grant-1");
        assert!(has_token(Some(dir.path()), Mode::Screen));
        assert!(
            has_token(Some(dir.path()), Mode::Region),
            "shares the grant"
        );
        assert!(!has_token(Some(dir.path()), Mode::Window), "another kind");
        assert!(!has_token(None, Mode::Screen));
        assert_eq!(read_token(&screen).as_deref(), Some("grant-1"));
        // A newer grant replaces the old one.
        store_token(&screen, "grant-2  ");
        assert_eq!(read_token(&screen).as_deref(), Some("grant-2"));
        store_token(&window, "grant-w");
        assert_eq!(forget_tokens(dir.path()), 2);
        assert!(!has_token(Some(dir.path()), Mode::Screen));
        assert_eq!(forget_tokens(dir.path()), 0);
    }

    #[test]
    fn a_blank_grant_file_is_no_grant() {
        let dir = tempfile::tempdir().unwrap();
        let path = token_path(dir.path(), Mode::Screen);
        store_token(&path, "");
        assert!(!has_token(Some(dir.path()), Mode::Screen));
        assert!(read_token(&path).is_none());
        // Forgetting removes the stale file, and forgetting again is a no-op.
        assert!(clear_token(&path));
        assert!(!clear_token(&path));
    }

    #[test]
    fn only_a_rejected_grant_is_retried_never_a_cancelled_dialog() {
        let rejected =
            anyhow::anyhow!(ashpd::Error::Response(ashpd::desktop::ResponseError::Other,));
        assert!(retry_without_token(true, &rejected));
        // The user closed the dialog: nothing to retry.
        let cancelled = anyhow::Error::new(ashpd::Error::Response(
            ashpd::desktop::ResponseError::Cancelled,
        ));
        assert!(!retry_without_token(true, &cancelled));
        // Without a remembered grant the error is the real one.
        assert!(!retry_without_token(false, &rejected));
        let other = anyhow::anyhow!("portal is down");
        assert!(retry_without_token(true, &other));
    }
}
