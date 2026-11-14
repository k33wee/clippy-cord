# Clippy Cord

A focused screen recorder for the COSMIC desktop.

<img src="./resources/screenshot.png" alt="Clippy Cord ready to record, with capture, audio, and save choices" width="360">

## Use

Add **Clippy Cord** in **COSMIC Settings → Desktop → Panel → Applets**.

**Start recording** asks for a display or window, then starts. For a screen portion, draw the area on the still preview. **Capture** chooses full screen, a window, or a portion. **Audio** mixes any speakers and microphones, or stays silent. **Save to** keeps the file on this page. The gear is reserved for later options.

Pause and stop stay available while a recording is running. Recordings are H.264 MP4 files, encoded on the GPU when the hardware encoder is available.

## Keyboard shortcut

In **COSMIC Settings → Keyboard → Custom Shortcuts**, add:

- **Name:** Clippy Cord
- **Command:** `cosmic-applet-clippy-cord --toggle`

The same controls open centered on the active screen. Press the shortcut again, Esc, or click outside to close.

## Install

Requires Rust 1.93+, COSMIC on Wayland, PipeWire, and GStreamer 1.22+.

```sh
sudo apt install build-essential pkg-config just libxkbcommon-dev libwayland-dev \
  libudev-dev libdbus-1-dev libfontconfig1-dev libfreetype6-dev \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  gstreamer1.0-pipewire gstreamer1.0-pulseaudio gstreamer1.0-plugins-base \
  gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly \
  gstreamer1.0-tools pulseaudio-utils
just build
sudo just install
```

`just run` opens the same controls in a window. `just check` formats, lints, and tests.

## License

GPL-3.0-or-later.
