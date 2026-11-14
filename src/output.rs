use std::fs;
use std::path::Path;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use tempfile::NamedTempFile;

/// Record beside the destination, then publish without clobbering. A crash
/// leaves a recoverable Matroska partial instead of a misleading final file.
pub struct Output {
    file: NamedTempFile,
    destination: PathBuf,
}

impl Output {
    pub fn new(destination: &Path) -> Result<Self> {
        if destination.exists() {
            bail!("The destination already exists. Choose a new filename.");
        }
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let container = destination
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("mkv")
            .to_lowercase();
        let file = tempfile::Builder::new()
            .prefix(".clippy-cord-")
            .suffix(format!(".{container}.part").as_str())
            .tempfile_in(parent)
            .context("Cannot create the recording file. Check the folder and available space.")?;
        Ok(Self {
            file,
            destination: destination.to_owned(),
        })
    }

    pub fn path(&self) -> &Path {
        self.file.path()
    }

    pub fn finish(self) -> Result<PathBuf> {
        if let Err(error) = self.file.as_file().sync_all() {
            let recovery = self
                .file
                .keep()
                .context("Could not preserve unflushed recording")?
                .1;
            bail!(
                "Could not flush recording to disk: {error}. Recording preserved at {}",
                recovery.display()
            );
        }
        let destination = self.destination;
        match self.file.persist_noclobber(&destination) {
            Ok(_) => {
                if let Some(parent) = destination.parent()
                    && let Ok(directory) = fs::File::open(parent)
                {
                    let _ = directory.sync_all();
                }
                Ok(destination)
            }
            Err(error) => {
                let reason = error.error.to_string();
                let recovery = error
                    .file
                    .keep()
                    .context("Could not preserve the completed recording")?
                    .1;
                bail!(
                    "Cannot save to {}: {reason}. Your recording is preserved at {}",
                    destination.display(),
                    recovery.display()
                );
            }
        }
    }

    pub fn recover(self) -> Result<Option<PathBuf>> {
        if self.file.as_file().metadata()?.len() == 0 {
            return Ok(None);
        }
        Ok(Some(
            self.file
                .keep()
                .context("Could not preserve partial recording")?
                .1,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn publishes_only_when_finished() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("recording.mkv");
        let mut output = Output::new(&destination).unwrap();
        output.file.write_all(b"recorded video").unwrap();
        assert!(!destination.exists());
        assert_eq!(output.finish().unwrap(), destination);
        assert_eq!(fs::read(destination).unwrap(), b"recorded video");
    }

    #[test]
    fn never_overwrites_existing_files_even_if_created_during_recording() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("recording.mkv");
        let mut output = Output::new(&destination).unwrap();
        output.file.write_all(b"new recording").unwrap();
        fs::write(&destination, b"original").unwrap();
        assert!(output.finish().is_err());
        assert_eq!(fs::read(&destination).unwrap(), b"original");
        assert!(Output::new(&destination).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn private_permissions_and_symlinks_cannot_clobber_other_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("recording.mkv");
        let mut output = Output::new(&destination).unwrap();
        assert_eq!(
            output
                .file
                .as_file()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        output.file.write_all(b"recorded video").unwrap();
        let unrelated = dir.path().join("unrelated");
        fs::write(&unrelated, b"original").unwrap();
        symlink(&unrelated, &destination).unwrap();
        assert!(output.finish().is_err());
        assert_eq!(fs::read(unrelated).unwrap(), b"original");
    }

    #[test]
    fn failed_recording_preserves_partial_but_empty_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("recording.mkv");
        let mut output = Output::new(&destination).unwrap();
        output.file.write_all(b"partial").unwrap();
        let recovered = output.recover().unwrap().unwrap();
        assert_eq!(fs::read(recovered).unwrap(), b"partial");
        assert!(
            Output::new(&destination)
                .unwrap()
                .recover()
                .unwrap()
                .is_none()
        );
    }
}
