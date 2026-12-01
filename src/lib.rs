pub mod app;
pub mod audio;
pub mod border_process;
pub mod cli;
pub mod encoder;
pub mod geometry;
pub mod ipc;
pub mod media;
pub mod output;
pub mod portal;
pub mod quality;
pub mod region;
pub mod settings;
pub mod tray;

/// GStreamer is initialized once for the whole process; every caller that
/// touches the registry or builds a pipeline goes through here.
pub(crate) fn ensure_gst_init() -> anyhow::Result<()> {
    static INIT: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    INIT.get_or_init(|| gst::init().map_err(|error| error.to_string()))
        .clone()
        .map_err(|error| anyhow::anyhow!("Cannot initialize GStreamer: {error}"))
}
