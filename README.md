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
- Hardware-first encoding: NVENC, VAAPI, or QSV when available, with a fast CPU fallback (up to 30 fps)
- Record any mix of speakers and microphones, or record silently
- Save to a chosen file or let Clippy Cord name the recording in **Videos** with a timestamp (never overwriting)
- Pause, resume, and stop from the popup; the elapsed time and encoder are shown while recording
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
<summary>Install with just</summary>

Requires Rust 1.93+ and the libcosmic build dependencies:

```bash
sudo apt install build-essential cargo cmake just pkgconf libxkbcommon-dev libwayland-dev \
  libgl1-mesa-dev libssl-dev libexpat1-dev libfontconfig-dev libfreetype-dev
```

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
