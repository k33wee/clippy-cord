//! The click-through border around a recorded region, as a process of its own.
//!
//! A layer surface takes no input only on a connection of its own. On the
//! one the applet shares with the panel (the panel hands its socket down, so
//! that applet surfaces can be embedded), the compositor gives a full-screen
//! surface the pointer and even the keyboard, whatever its input region and
//! keyboard interactivity: a desktop nobody can click for as long as the
//! recording runs. So the border is drawn by a child process, on its own
//! connection, with nothing but sctk: one transparent layer surface, an
//! empty input region, and four bars in shared memory.
//!
//! Usage: `cosmic-applet-clippy-cord --border X,Y,W,H,SW,SH,RRGGBB`: the
//! rectangle in stream pixels of a `SWxSH` stream, and the accent colour. The parent kills the process when the recording ends; a watchdog
//! exits it if the parent dies.

use std::num::NonZeroU32;
use std::time::Duration;

use anyhow::{Context, Result, bail};

/// A tiny `pipe`, so a hex colour reads as one expression.
trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> Pipe for T {}
use cosmic::cctk::sctk::compositor::{CompositorHandler, CompositorState, Region};
use cosmic::cctk::sctk::output::{OutputHandler, OutputState};
use cosmic::cctk::sctk::reexports::client::{
    Connection, QueueHandle, globals::registry_queue_init, protocol::wl_output, protocol::wl_shm,
    protocol::wl_surface,
};
use cosmic::cctk::sctk::registry::{ProvidesRegistryState, RegistryState};
use cosmic::cctk::sctk::shell::WaylandSurface;
use cosmic::cctk::sctk::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use cosmic::cctk::sctk::shm::{Shm, ShmHandler};
use cosmic::cctk::sctk::{
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
    registry_handlers,
};

use crate::geometry::{self, Crop};

/// The arguments of `--border`, parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Border {
    pub crop: Crop,
    /// The stream's size, which the crop is in pixels of.
    pub stream: (u32, u32),
    /// The accent colour, `0xRRGGBB`.
    pub accent: u32,
}

impl Border {
    /// `X,Y,W,H,SW,SH,RRGGBB`, all in decimal but the colour.
    pub fn parse(text: &str) -> Result<Self> {
        let message = "A border is written X,Y,W,H,SW,SH,RRGGBB";
        let mut parts = text.split(',').map(str::trim);
        let mut number = || {
            parts
                .next()
                .with_context(|| format!("{message} (got \"{text}\")"))?
                .parse::<u32>()
                .with_context(|| format!("{message} (got \"{text}\")"))
        };
        let (x, y, w, h) = (number()?, number()?, number()?, number()?);
        let (sx, sy) = (number()?, number()?);
        let accent = parts
            .next()
            .context(message)?
            .trim_start_matches("#")
            .pipe(|digits: &str| u32::from_str_radix(digits, 16))
            .with_context(|| format!("{message} (got \"{text}\")"))?;
        if parts.next().is_some() {
            bail!("{message} (got \"{text}\")");
        }
        Ok(Self {
            crop: Crop {
                left: x,
                top: y,
                width: w,
                height: h,
            },
            stream: (sx, sy),
            accent,
        })
    }

    /// The arguments for the child process, as `parse` reads them.
    #[must_use]
    pub fn arguments(&self) -> String {
        let c = self.crop;
        format!(
            "{},{},{},{},{},{},{:06x}",
            c.left, c.top, c.width, c.height, self.stream.0, self.stream.1, self.accent
        )
    }
}

/// Draws the border until the parent goes away.
pub fn run(border: Border) -> Result<()> {
    exit_with_parent();
    let conn = Connection::connect_to_env().context("Cannot connect to the compositor")?;
    let (globals, mut event_queue) = registry_queue_init(&conn)?;
    let qh = event_queue.handle();
    let compositor =
        CompositorState::bind(&globals, &qh).context("wl_compositor is unavailable")?;
    let layer_shell =
        LayerShell::bind(&globals, &qh).context("The wlr-layer-shell protocol is unavailable")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm is unavailable")?;

    let surface = compositor.create_surface(&qh);
    // Click-through from the first commit: an empty input region.
    let region = Region::new(&compositor).context("wl_compositor is unavailable")?;
    surface.set_input_region(Some(region.wl_region()));
    let layer = layer_shell.create_layer_surface(
        &qh,
        surface,
        Layer::Top,
        Some("clippy-cord-region-border"),
        None,
    );
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_exclusive_zone(-1);
    layer.set_size(0, 0);
    layer.commit();

    let mut state = BorderState {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        shm,
        border,
        layer,
        // Kept alive: the surface's input region, empty, for as long as it lives.
        _region: region,
        scale: 1,
        size: (1, 1),
        drawn: false,
        exit: false,
    };
    loop {
        event_queue
            .blocking_dispatch(&mut state)
            .context("The compositor connection failed")?;
        if state.exit {
            return Ok(());
        }
    }
}

/// Ends with the parent: the recording's process kills this one when the
/// recording ends; this covers a parent that crashes instead.
fn exit_with_parent() {
    let parent = std::os::unix::process::parent_id();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(1));
            if !std::path::Path::new(&format!("/proc/{parent}")).exists() {
                std::process::exit(0);
            }
        }
    });
}

struct BorderState {
    registry_state: RegistryState,
    output_state: OutputState,
    shm: Shm,
    border: Border,
    layer: LayerSurface,
    _region: Region,
    /// Buffer scale the compositor asked for.
    scale: u32,
    /// The surface's size in logical pixels, from its configure.
    size: (u32, u32),
    drawn: bool,
    exit: bool,
}

impl BorderState {
    fn draw(&mut self, qh: &QueueHandle<Self>) {
        let (width, height) = (self.size.0 * self.scale, self.size.1 * self.scale);
        let (Some(width), Some(height)) = (NonZeroU32::new(width), NonZeroU32::new(height)) else {
            return;
        };
        let stride = width.get() as i32 * 4;
        let mut pool = match cosmic::cctk::sctk::shm::slot::SlotPool::new(
            (stride as usize) * height.get() as usize,
            &self.shm,
        ) {
            Ok(pool) => pool,
            Err(error) => {
                eprintln!("Border: cannot allocate a buffer: {error}");
                self.exit = true;
                return;
            }
        };
        let (buffer, canvas) = match pool.create_buffer(
            width.get() as i32,
            height.get() as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(created) => created,
            Err(error) => {
                eprintln!("Border: cannot create a buffer: {error}");
                self.exit = true;
                return;
            }
        };
        canvas.fill(0);
        let accent = self.border.accent;
        let (r, g, b) = ((accent >> 16) & 0xff, (accent >> 8) & 0xff, accent & 0xff);
        let pixel = ((0xffu32 << 24) | (r << 16) | (g << 8) | b).to_le_bytes();
        let (surface_width, surface_height) = (self.size.0 as f32, self.size.1 as f32);
        for bar in geometry::border_bars(
            self.border.crop,
            self.border.stream,
            (surface_width, surface_height),
        )
        .into_iter()
        .flatten()
        {
            // Bars are in logical pixels; the canvas is in buffer pixels.
            let x0 = (bar.x * self.scale as f32).floor().max(0.0) as usize;
            let y0 = (bar.y * self.scale as f32).floor().max(0.0) as usize;
            let x1 = ((bar.x + bar.width) * self.scale as f32).ceil() as usize;
            let y1 = ((bar.y + bar.height) * self.scale as f32).ceil() as usize;
            for y in y0..y1.min(height.get() as usize) {
                let row = y * stride as usize;
                for x in x0..x1.min(width.get() as usize) {
                    canvas[row + x * 4..row + x * 4 + 4].copy_from_slice(&pixel);
                }
            }
        }
        let surface = self.layer.wl_surface();
        surface.set_buffer_scale(self.scale as i32);
        surface.damage_buffer(0, 0, width.get() as i32, height.get() as i32);
        if let Err(error) = buffer.attach_to(surface) {
            eprintln!("Border: cannot attach the buffer: {error}");
            self.exit = true;
            return;
        }
        let _ = qh;
        self.layer.commit();
        self.drawn = true;
    }
}

impl CompositorHandler for BorderState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        self.scale = u32::try_from(new_factor).unwrap_or(1).max(1);
        if self.drawn {
            self.draw(qh);
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for BorderState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for BorderState {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        // Anchored to every edge: the compositor sizes the surface to the
        // output, once, and never resizes it again.
        self.size = (configure.new_size.0.max(1), configure.new_size.1.max(1));
        if !self.drawn {
            self.draw(qh);
        }
    }
}

impl ShmHandler for BorderState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for BorderState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers!(OutputState);
}

delegate_compositor!(BorderState);
delegate_output!(BorderState);
delegate_shm!(BorderState);
delegate_layer!(BorderState);
delegate_registry!(BorderState);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_border_round_trips_through_its_arguments() {
        let border = Border {
            crop: Crop {
                left: 860,
                top: 360,
                width: 860,
                height: 360,
            },
            stream: (3440, 1440),
            accent: 0x9a60c8,
        };
        assert_eq!(border.arguments(), "860,360,860,360,3440,1440,9a60c8");
        assert_eq!(Border::parse(&border.arguments()).unwrap(), border);
        assert_eq!(
            Border::parse("1,2,3,4,5,6,#ABCDEF").unwrap().accent,
            0xabcdef
        );
        for bad in [
            "",
            "1,2,3",
            "1,2,3,4,5,6,zz",
            "1,2,3,4,5,6,000000,7",
            "1,2,3,4,5,6",
        ] {
            assert!(Border::parse(bad).is_err(), "{bad}");
        }
    }
}
