# Clippy Cord

A focused **COSMIC panel applet** for screen recording. Built with Rust and libcosmic, following [Clippy Land](https://github.com/k33wee/clippy-land)'s applet conventions.

- Record a **full display**, **one window**, or a **screen portion**.
- Choose any combination of **microphones and audio outputs**, including virtual devices.
- **Start, pause, resume, stop, and save**. Paused time is excluded from audio and video.
- A **red panel indicator** means recording; **amber pause bars** mean paused. The popup shows elapsed recording time.
- **GPU-first H.264 encoding**, with a fast CPU fallback. Video and mixed Opus audio are saved to a chosen **Matroska (`.mkv`)** file.

No streaming, scene graphs, editing suite, accounts, or cloud uploads.

## Use

1. Add **Clippy Cord** in **COSMIC Settings → Desktop → Panel → Applets**.
2. Choose **Full screen**, **Window**, or **Screen portion**, then **Choose what to record…**. COSMIC's capture portal asks for permission each time.
3. For a screen portion, choose a display, drag a rectangle on the still preview, and select **Use selection**. The preview is not a recording.
4. Select audio sources. Output monitors capture system sound; inputs capture microphones. All are off initially for privacy. Multiple sources are mixed into one stereo track at conservative levels to avoid clipping.
5. **Choose file…**, then **Start recording**. **Pause** suspends audio and video together. **Stop & save** finalizes the file. Closing the popup does not stop recording.

A display selection means one entire display, not a combined multi-monitor canvas. Source selection and the filename are locked during recording. After saving, choose a fresh target and file for the next recording. Closing the standalone window during a recording finishes and saves it first.

## Build and install

Requires **Rust 1.93+**, COSMIC on Wayland, PipeWire with its PulseAudio compatibility service, `xdg-desktop-portal-cosmic`, **GStreamer 1.22+**, and `pactl`. The lockfile pins libcosmic and its dependencies.

On Pop!_OS / Ubuntu:

```sh
sudo apt install build-essential pkg-config just libxkbcommon-dev libwayland-dev \
  libudev-dev libdbus-1-dev libfontconfig1-dev libfreetype6-dev \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  gstreamer1.0-pipewire gstreamer1.0-pulseaudio gstreamer1.0-plugins-base \
  gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly \
  gstreamer1.0-tools pulseaudio-utils ffmpeg
just build
sudo just install
```

For a user-local installation: `just prefix="$HOME/.local" install` after building. Make sure `~/.local/bin` is on your session's `PATH`. Log out and back in if the applet list has not refreshed. Uninstall with `sudo just uninstall`, or `just prefix="$HOME/.local" uninstall` for a local install.

For development, `just run` opens the same controls in a regular window. Without a panel host, the binary automatically uses standalone mode. `--standalone` forces it.

## Encoding and resource use

The app tests encoders with real frames, not just plugin names. Selection order is NVIDIA NVENC with GPU conversion, modern VA-API with GPU conversion, Intel Quick Sync, legacy VA-API, NVENC with CPU conversion, then x264 ultrafast. A failed encoder at recording startup falls through to the next tested candidate. The selected backend is shown in the UI.

Capture uses the portal-provided PipeWire remote and embedded cursor when supported. xdg-desktop-portal-cosmic allows exactly **one** stream connection per capture session, so Clippy Cord holds a single capture pipeline for the whole selection: the region preview taps it through a tee, and the encoder branch attaches at record start without reopening the stream. Recording is capped at **30 fps** with frame dropping rather than duplication; no live preview, audio meters, or idle animation runs during recording. GPU upload/conversion is used where the backend supports it. Region cropping and some PipeWire/driver combinations still require CPU copies; **zero-copy and a particular CPU percentage are not guaranteed**. The CPU fallback uses two encoder threads and two conversion threads.

For Intel/AMD, install the appropriate VA-API driver and GStreamer VA plugin; NVIDIA requires a driver with NVENC support and the GStreamer `nvcodec` plugin. Plugin packaging varies by distribution. A GPU or installed driver alone does not guarantee a usable encoder. `gst-inspect-1.0 nvh264enc` / `gst-inspect-1.0 vah264enc` help diagnose missing plugins. Clippy Cord logs rejected backends to stderr.

## File safety and privacy

Recordings stay local. Audio is opt-in; only explicitly selected sources are captured. Capture permissions are never restored silently. A region uses a full-display portal stream cropped locally; the app only encodes the selected rectangle, but the portal permission covers that display.

Recordings are written to a private `.clippy-cord-*.mkv.part` file beside the chosen destination and published only after the stream is finalized. Existing files are **never overwritten**, even if another process creates the destination during recording. On a pipeline error, nonempty partial recordings are preserved and their path is shown. A crash may leave a partial in the destination folder; Matroska can often be recovered using `ffmpeg -i partial.mkv.part -c copy recovered.mkv`, but recovery is not guaranteed.

Audio device discovery uses `pactl`; capture uses GStreamer's PulseAudio source against PipeWire. A disconnected audio source or revoked capture produces an error rather than silently dropping selected audio. If a captured window changes its dimensions, the current pipeline may need to be stopped and the window reselected.

## Checks

```sh
just check
```

Tests cover selection geometry (including HiDPI and reversed drags), device discovery, no-clobber saves and recovery, real CPU encoding, and an actual cropped video with two mixed audio sources. The media test pauses/resumes, stops while paused, inspects the saved streams/duration with `ffprobe`, and decodes the recording with FFmpeg. `ffmpeg` is only a test/recovery tool, not the recording backend. Automated tests do not grant portal permissions or prove every GPU/desktop combination; those require a live COSMIC session.

## License

GPL-3.0-or-later.
