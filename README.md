# clippy-cord

![GitHub License](https://img.shields.io/github/license/k33wee/clippy-cord)
![GitHub Repo stars](https://img.shields.io/github/stars/k33wee/clippy-cord)

COSMIC panel applet for recording your screen, a window, or a region of it.

Pick what to capture, press **Start recording**, and get an MP4 in your Videos folder. Hardware encoding (NVENC, VAAPI, QSV) is used whenever the machine has one.

<img src="./resources/screenshots/home.png" alt="Clippy Cord home page with capture mode, audio, destination, and the Start recording button" width="360">

## Usage

Open **COSMIC Settings → Desktop → Panel → Applets** and add "Clippy Cord" to your panel.
You might need to log out and back in to see the applet in the list of available applets.

Click the panel icon to open the recorder. **Start recording** asks for a display or window (or a display, then a region to draw) and records it; the panel icon turns red while recording. Open the popup again to pause, resume, or stop and save. The panel icon is dimmed when idle and shows the recording state at a glance.

## Guides

<details>
<summary>Features</summary>

- Capture the full screen, one window, or a drawn region, through the freedesktop portal
- While a screen portion is being recorded, a border just outside it shows what is captured. It is click-through, never appears in the video, and goes away when the recording ends
- The screen-share permission is asked once per kind of target and remembered until you revoke it or choose **Ask me again**
- Hardware-first encoding: NVENC, VAAPI, or QSV when available, with a fast CPU fallback (capped at 720p)
- Recording quality you choose: Balanced, High, or Maximum; 30 or 60 fps; and the full resolution or a 1080p/720p cap. The bitrate scales with the pixels being encoded, so a 1440p or 60 fps recording is not starved
- Record any mix of speakers and microphones, or record silently
- Save to a chosen file or let Clippy Cord name the recording in **Videos** with a timestamp (never overwriting)
- Pause, resume, and stop from the popup; the elapsed time and encoder are shown while recording
- A status-area (tray) indicator while recording: a red dot (amber pause bars when paused) with a menu showing the elapsed time and Pause/Resume/Stop. It appears with the recording and leaves with it, on desktops that host StatusNotifierItems
- Mute the microphone from the popup mid-recording while the screen (and system audio) keep recording
- A 3-second countdown before a screen recording (off by default for windows and switchable in Settings). The encoder starts behind it, so the first frame after it is already recorded, and Clippy Cord's own popup is never in the opening frames
- Remembers your capture mode, audio sources, recording quality, and save folder between sessions (`~/.config/clippy-cord/config.json`)
- A keyboard shortcut opens the recorder centered on the active window (see below)

</details>

<details>
<summary>Set up a keyboard shortcut</summary>

Go to **COSMIC Settings → Keyboard → Custom Shortcuts** and add:

- **Name:** Clippy Cord
- **Command:** `cosmic-applet-clippy-cord --toggle`
- **Shortcut:** the keys you want

`--toggle` asks the running applet to open its card centered on the active screen. The card closes when it loses keyboard focus; **Esc** closes it too.

</details>

<details>
<summary>Use it from a terminal or a script</summary>

```bash
# what this machine can record with, and why not more
cosmic-applet-clippy-cord --check

# record the display (the portal asks which) with a microphone, until Ctrl+C
cosmic-applet-clippy-cord --cli --audio "alsa_input.usb-headset.mono-fallback"

# a part of the display, 60 fps, High quality, stopped by itself after 90 seconds
cosmic-applet-clippy-cord --cli --region 100,50,1280x720 --fps 60 --profile high --duration 90s

# stop what the applet is recording, without opening it
cosmic-applet-clippy-cord --stop
```

`--cli` still asks which display to share the first time (it remembers afterwards), prints the saved file's path as its last line, and exits 0 on success, 1 if the recording could not be made, 2 for a wrong command line. Device names for `--audio` are the first column of `--check`.

</details>

<details>
<summary>Install with just</summary>

Requires Rust 1.93+ and the libcosmic build dependencies:

```bash
sudo apt install build-essential cargo cmake just pkgconf libxkbcommon-dev libwayland-dev \
  libgl1-mesa-dev libssl-dev libexpat1-dev libfontconfig-dev libfreetype-dev
```

At runtime it needs GStreamer with PipeWire capture (`gstreamer1.0-pipewire`, `gstreamer1.0-plugins-base`,
`-good`, `-bad`) and an H.264 encoder: the NVIDIA/CUDA/VA-API/QSV plugins for hardware encoding, or
`gstreamer1.0-plugins-ugly` for x264. `plugins-bad` alone gives the OpenH264 software fallback.

```bash
# format check, clippy, and tests
just check

# build the release binary
just build

# install system-wide under /usr (log out and in, or restart the panel, to see it)
sudo just install
sudo just uninstall
```

</details>

<details>
<summary>Run the tests</summary>

```bash
# unit tests
just test

# a live recording through the portal (needs a Wayland session)
cargo test --test live_recording -- --ignored
```

For development, `just run` opens the popup as a regular window (`--standalone`).

</details>

<details>
<summary>Technical notes</summary>

- App ID: `io.github.k33wee.clippy-cord`
- Capture goes through the XDG desktop portal (PipeWire); frames stay on the GPU for hardware encoders
- The recorder runs in a background thread and talks to the applet over a channel; closing the popup never stops a recording
- Built on [libcosmic](https://github.com/pop-os/libcosmic)

</details>

## Attribution

- "COSMIC" is a desktop environment by System76.
