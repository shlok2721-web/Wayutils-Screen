use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm,
    output::{OutputData, OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_region, wl_seat, wl_shm, wl_surface},
    Connection, Proxy, QueueHandle,
};

use crate::constants::{CONTROL_BAR_HEIGHT, REGION_BORDER_COLOR, REGION_BORDER_WIDTH};
use crate::types::{Region, RecordingCommand};

#[derive(Clone, Copy, Debug)]
struct OutputRect {
    id: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl OutputRect {
    fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    fn contains_point(self, x: i64, y: i64) -> bool {
        let left = i64::from(self.x);
        let top = i64::from(self.y);
        let right = i64::from(self.right());
        let bottom = i64::from(self.bottom());
        x >= left && x < right && y >= top && y < bottom
    }

    fn distance_squared_to_point(self, x: i64, y: i64) -> i128 {
        let left = i64::from(self.x);
        let top = i64::from(self.y);
        let right = i64::from(self.right());
        let bottom = i64::from(self.bottom());

        let dx = if x < left {
            left - x
        } else if x >= right {
            x - right + 1
        } else {
            0
        };

        let dy = if y < top {
            top - y
        } else if y >= bottom {
            y - bottom + 1
        } else {
            0
        };

        let dx = i128::from(dx);
        let dy = i128::from(dy);
        dx * dx + dy * dy
    }
}

fn output_rect_from_info(info: &smithay_client_toolkit::output::OutputInfo) -> Option<OutputRect> {
    let (fallback_width, fallback_height) = info
        .modes
        .iter()
        .find(|mode| mode.current)
        .or_else(|| info.modes.first())
        .map(|mode| mode.dimensions)
        .unwrap_or((0, 0));

    let (width, height) = info
        .logical_size
        .unwrap_or((fallback_width, fallback_height));
    if width <= 0 || height <= 0 {
        return None;
    }

    let (x, y) = info.logical_position.unwrap_or(info.location);

    Some(OutputRect {
        id: info.id,
        x,
        y,
        width,
        height,
    })
}

fn output_rects_from_state(output_state: &OutputState) -> Vec<OutputRect> {
    output_state
        .outputs()
        .filter_map(|output| output_state.info(&output))
        .filter_map(|info| output_rect_from_info(&info))
        .collect()
}

fn output_id(output: &wl_output::WlOutput) -> Option<u32> {
    output
        .data::<OutputData>()
        .map(|data| data.with_output_info(|info| info.id))
}

fn recording_toolbar_icons() -> &'static [Option<image::RgbaImage>; 3] {
    static ICONS: OnceLock<[Option<image::RgbaImage>; 3]> = OnceLock::new();
    ICONS.get_or_init(|| {
        let bytes: [&[u8]; 3] = [
            include_bytes!("../assets/icons/save.png"),
            include_bytes!("../assets/icons/orb.png"),
            include_bytes!("../assets/icons/logout.png"),
        ];
        bytes
        .map(|bytes| {
            image::load_from_memory(bytes).ok().map(|decoded| {
                image::imageops::resize(
                    &decoded.to_rgba8(),
                    24,
                    24,
                    image::imageops::FilterType::Lanczos3,
                )
            })
        })
    })
}

/// Width of one toolbar button (Save / Pause / Quit).
const TOOLBAR_BUTTON_W: u32 = 64;
/// Gap between the toolbar and the bottom edge of the recorded area.
const TOOLBAR_MARGIN: u32 = 10;

/// Position and size `(x, y, w, h)` of the compact recording toolbar inside a
/// surface of `width` x `height`: centred along the bottom edge, so it is
/// visible and reachable for fullscreen recordings and never spans the whole
/// screen. Drawing, hit-testing and the input region all use this one
/// function so they can't drift apart.
fn toolbar_rect(width: u32, height: u32) -> (u32, u32, u32, u32) {
    let h = CONTROL_BAR_HEIGHT.min(height);
    let w = (TOOLBAR_BUTTON_W * 3).min(width);
    let x = (width - w) / 2;
    let inset = REGION_BORDER_WIDTH + TOOLBAR_MARGIN;
    let y = height.saturating_sub(h + inset);
    (x, y, w, h)
}

/// Which toolbar button (0 = Save, 1 = Pause/Resume, 2 = Quit) is at the
/// surface-local point `(px, py)`, if any.
fn toolbar_button_at(width: u32, height: u32, px: f64, py: f64) -> Option<u32> {
    let (x, y, w, h) = toolbar_rect(width, height);
    if px < x as f64 || px >= (x + w) as f64 || py < y as f64 || py >= (y + h) as f64 {
        return None;
    }
    let segment = (w / 3).max(1);
    Some((((px - x as f64) as u32) / segment).min(2))
}

/// Fits the overlay surface inside its output. A fullscreen recording would
/// otherwise ask for `output + 2 * border` pixels at a negative margin, which
/// compositors clamp or reject, pushing the bottom toolbar off-screen.
/// Returns `(width, height, margin_top, margin_left)`.
fn clamp_overlay_to_output(
    width: u32,
    height: u32,
    margin_top: i32,
    margin_left: i32,
    out_w: i32,
    out_h: i32,
) -> (u32, u32, i32, i32) {
    let width = width.min(out_w.max(1) as u32);
    let height = height.min(out_h.max(1) as u32);
    let top = margin_top.clamp(0, (out_h - height as i32).max(0));
    let left = margin_left.clamp(0, (out_w - width as i32).max(0));
    (width, height, top, left)
}

fn draw_recording_toolbar(
    canvas: &mut [u8],
    width: u32,
    height: u32,
    hover: Option<u32>,
    paused: bool,
) {
    let (tx, ty, tw, th) = toolbar_rect(width, height);
    fill_rect(canvas, width, tx, ty, tw, th, [24, 24, 28, 245]);
    let segment = (tw / 3).max(1);
    let icons = recording_toolbar_icons();
    for index in 0..3u32 {
        let x0 = tx + index * segment;
        let x1 = if index == 2 { tx + tw } else { tx + (index + 1) * segment };
        let bg = if hover == Some(index) {
            [250, 249, 255, 255]
        } else {
            [228, 226, 255, 244]
        };
        fill_rect(
            canvas,
            width,
            x0 + 3,
            ty + 3,
            x1.saturating_sub(x0 + 6),
            th.saturating_sub(6),
            bg,
        );
        if index == 1 && paused {
            // Replace the pause glyph with a simple play triangle on resume.
            let cx = x0 + (x1 - x0) / 2;
            let cy = ty + th / 2;
            for row in 0..14u32 {
                let half = row / 2;
                fill_rect(
                    canvas,
                    width,
                    cx.saturating_sub(5),
                    cy.saturating_sub(7) + row,
                    6 + half,
                    1,
                    [52, 45, 110, 255],
                );
            }
        } else if let Some(icon) = &icons[index as usize] {
            let ix = x0 + (x1 - x0).saturating_sub(24) / 2;
            let iy = ty + th.saturating_sub(24) / 2;
            for sy in 0..24u32 {
                for sx in 0..24u32 {
                    let px = icon.get_pixel(sx, sy).0;
                    let dx = ix + sx;
                    let dy = iy + sy;
                    if dx >= width || dy >= height {
                        continue;
                    }
                    let dst = ((dy * width + dx) * 4) as usize;
                    let a = px[3] as u32;
                    if a == 0 || dst + 3 >= canvas.len() {
                        continue;
                    }
                    for c in 0..3 {
                        canvas[dst + c] = ((px[2 - c] as u32 * a
                            + canvas[dst + c] as u32 * (255 - a))
                            / 255) as u8;
                    }
                    canvas[dst + 3] = 255;
                }
            }
        }
    }
}

fn find_output_by_id(output_state: &OutputState, id: u32) -> Option<wl_output::WlOutput> {
    output_state
        .outputs()
        .find(|output| output_id(output) == Some(id))
}

fn select_output_for_region(region: &Region, outputs: &[OutputRect]) -> Option<OutputRect> {
    if outputs.is_empty() {
        return None;
    }

    let center_x = i64::from(region.x).saturating_add(i64::from(region.w) / 2);
    let center_y = i64::from(region.y).saturating_add(i64::from(region.h) / 2);

    if let Some(output) = outputs
        .iter()
        .copied()
        .find(|output| output.contains_point(center_x, center_y))
    {
        return Some(output);
    }

    outputs
        .iter()
        .copied()
        .min_by_key(|output| output.distance_squared_to_point(center_x, center_y))
}

pub struct RegionOverlay {
    stop_flag: Arc<AtomicBool>,
    /// Pause state pushed in from outside (hotkeys), so the toolbar glyph
    /// stays in sync no matter how the recording was paused.
    paused_flag: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RegionOverlay {
    /// Spawns the region border overlay thread and waits for initialization.
    /// This variant is purely visual (click-through, no keyboard focus) -
    /// used for the scrolling-screenshot selection border, which already has
    /// its own preview overlay/terminal handling keyboard input.
    pub fn new(region: Region) -> Result<Self> {
        Self::spawn(region, None)
    }

    /// Like [`RegionOverlay::new`], but adds a clickable three-button
    /// toolbar along the bottom edge. The rest of the recorded interior
    /// remains click-through.
    pub fn new_for_recording(region: Region) -> Result<(Self, mpsc::Receiver<RecordingCommand>)> {
        let (tx, rx) = mpsc::channel();
        let overlay = Self::spawn(region, Some(tx))?;
        Ok((overlay, rx))
    }

    fn spawn(region: Region, command_tx: Option<mpsc::Sender<RecordingCommand>>) -> Result<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = stop_flag.clone();
        let ready = Arc::new(AtomicBool::new(false));
        let ready_clone = ready.clone();
        let paused_flag = Arc::new(AtomicBool::new(false));
        let paused_clone = paused_flag.clone();

        let handle = thread::spawn(move || {
            if let Err(err) =
                run_region_overlay(region, stop_clone, ready_clone, command_tx, paused_clone)
            {
                log::warn!("region overlay failed: {err}");
            }
        });

        thread::sleep(Duration::from_millis(200));
        if !ready.load(Ordering::Relaxed) {
            bail!("region overlay did not initialize in time");
        }

        Ok(Self {
            stop_flag,
            paused_flag,
            handle: Some(handle),
        })
    }

    /// Updates the toolbar's pause/resume glyph.
    pub fn set_paused(&self, paused: bool) {
        self.paused_flag.store(paused, Ordering::Relaxed);
    }

    /// Stops the region overlay thread and joins it.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RegionOverlay {
    fn drop(&mut self) {
        self.stop();
    }
}

struct RegionBorder {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    shm: Shm,
    pool: Option<SlotPool>,
    layer: Option<LayerSurface>,
    width: u32,
    height: u32,
    configured: bool,
    exit: bool,

    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    hover_button: Option<u32>,
    paused: bool,
    /// Tracks whether Ctrl is currently held, so Ctrl+S/Ctrl+Q can be told
    /// apart from the plain `s`/`q` letter keys (which should do nothing
    /// here - this border is only ever focused deliberately, by clicking
    /// its own strip, so there's no risk of stealing a stray `s` or `q`
    /// meant for whatever's being recorded, but Ctrl avoids any doubt).
    ctrl_held: bool,
    /// `Some` only for the `--record` border (see `new_for_recording`); the
    /// plain `new` border never grabs keyboard focus at all.
    command_tx: Option<mpsc::Sender<RecordingCommand>>,
}

impl RegionBorder {
    fn draw(&mut self, _qh: &QueueHandle<Self>) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        let Some(layer) = self.layer.as_ref() else {
            return;
        };
        let Some(pool) = self.pool.as_mut() else {
            return;
        };

        let needed = (self.width * self.height * 4) as usize;
        if pool.len() < needed {
            if let Err(err) = pool.resize(needed) {
                log::warn!("region overlay pool resize failed: {err}");
                return;
            }
        }

        let stride = self.width as i32 * 4;
        let (buffer, canvas) = match pool.create_buffer(
            self.width as i32,
            self.height as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(result) => result,
            Err(err) => {
                log::warn!("region overlay buffer create failed: {err}");
                return;
            }
        };

        canvas.fill(0);
        draw_border(canvas, self.width, self.height);
        if self.command_tx.is_some() {
            draw_recording_toolbar(canvas, self.width, self.height, self.hover_button, self.paused);
        }

        layer
            .wl_surface()
            .damage_buffer(0, 0, self.width as i32, self.height as i32);
        if let Err(err) = buffer.attach_to(layer.wl_surface()) {
            log::warn!("region overlay buffer attach failed: {err}");
            return;
        }
        layer.commit();
    }
}

impl CompositorHandler for RegionBorder {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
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

impl OutputHandler for RegionBorder {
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

impl LayerShellHandler for RegionBorder {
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
        if configure.new_size.0 != 0 && configure.new_size.1 != 0 {
            self.width = configure.new_size.0;
            self.height = configure.new_size.1;
        }
        self.configured = true;
        self.draw(qh);
    }
}

impl ShmHandler for RegionBorder {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl SeatHandler for RegionBorder {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if self.command_tx.is_some() && capability == Capability::Keyboard && self.keyboard.is_none()
        {
            if let Ok(keyboard) = self.seat_state.get_keyboard(qh, &seat, None) {
                self.keyboard = Some(keyboard);
            }
        }

        if self.command_tx.is_some() && capability == Capability::Pointer && self.pointer.is_none() {
            if let Ok(pointer) = self.seat_state.get_pointer(qh, &seat) {
                self.pointer = Some(pointer);
            }
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            if let Some(keyboard) = self.keyboard.take() {
                keyboard.release();
            }
        }
        if capability == Capability::Pointer {
            if let Some(pointer) = self.pointer.take() {
                pointer.release();
            }
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for RegionBorder {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _: u32,
    ) {
    }

    fn press_key(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        let Some(tx) = &self.command_tx else {
            return;
        };
        if event.keysym == Keysym::space {
            let _ = tx.send(RecordingCommand::TogglePause);
            self.paused = !self.paused;
            self.draw(qh);
            return;
        }
        if !self.ctrl_held {
            return;
        }
        // Ctrl+S saves and Ctrl+Q discards; ordinary typing is left alone.
        if matches!(event.keysym, Keysym::s | Keysym::S) {
            let _ = tx.send(RecordingCommand::Save);
        } else if matches!(event.keysym, Keysym::q | Keysym::Q) {
            let _ = tx.send(RecordingCommand::Discard);
        }
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: u32,
    ) {
        self.ctrl_held = modifiers.ctrl;
    }
}

impl PointerHandler for RegionBorder {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            let Some(layer) = self.layer.as_ref() else {
                continue;
            };
            if &event.surface != layer.wl_surface() {
                continue;
            }
            match event.kind {
                PointerEventKind::Press { .. } => {
                    let (x, y) = event.position;
                    if let (Some(index), Some(tx)) = (
                        toolbar_button_at(self.width, self.height, x, y),
                        &self.command_tx,
                    ) {
                        let command = match index {
                            0 => RecordingCommand::Save,
                            1 => RecordingCommand::TogglePause,
                            _ => RecordingCommand::Discard,
                        };
                        let _ = tx.send(command);
                        if index == 1 {
                            self.paused = !self.paused;
                            self.draw(qh);
                        }
                    }
                }
                PointerEventKind::Motion { .. } => {
                    let (x, y) = event.position;
                    let hover = toolbar_button_at(self.width, self.height, x, y);
                    if hover != self.hover_button {
                        self.hover_button = hover;
                        self.draw(qh);
                    }
                }
                PointerEventKind::Leave { .. } => {
                    if self.hover_button.take().is_some() {
                        self.draw(qh);
                    }
                }
                _ => {}
            }
        }
    }
}

delegate_compositor!(RegionBorder);
delegate_output!(RegionBorder);
delegate_shm!(RegionBorder);
delegate_layer!(RegionBorder);
delegate_seat!(RegionBorder);
delegate_keyboard!(RegionBorder);
delegate_pointer!(RegionBorder);
delegate_registry!(RegionBorder);

impl ProvidesRegistryState for RegionBorder {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers!(OutputState, SeatState);
}

impl wayland_client::Dispatch<wl_region::WlRegion, ()> for RegionBorder {
    fn event(
        _state: &mut Self,
        _proxy: &wl_region::WlRegion,
        _event: wl_region::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

fn run_region_overlay(
    region: Region,
    stop_flag: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    command_tx: Option<mpsc::Sender<RecordingCommand>>,
    paused_flag: Arc<AtomicBool>,
) -> Result<()> {
    log::info!("Starting region overlay thread");
    let conn = Connection::connect_to_env().context("failed to connect to Wayland")?;
    let (globals, mut event_queue) =
        registry_queue_init(&conn).context("failed to init Wayland registry")?;
    let qh = event_queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor not available")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("layer-shell not available")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm not available")?;
    let seat_state = SeatState::new(&globals, &qh);

    let wants_keyboard = command_tx.is_some();
    let mut border_state = RegionBorder {
        registry_state: RegistryState::new(&globals),
        seat_state,
        output_state: OutputState::new(&globals, &qh),
        shm,
        pool: None,
        layer: None,
        width: 1,
        height: 1,
        configured: false,
        exit: false,
        keyboard: None,
        pointer: None,
        hover_button: None,
        paused: false,
        ctrl_held: false,
        command_tx,
    };

    event_queue
        .roundtrip(&mut border_state)
        .context("failed to gather output geometry")?;

    let output_rects = output_rects_from_state(&border_state.output_state);
    log::debug!("region overlay output rects: {output_rects:?}");
    let selected_output_rect = select_output_for_region(&region, &output_rects);
    log::debug!("region overlay selected output: {selected_output_rect:?}");
    let selected_output = selected_output_rect
        .and_then(|rect| find_output_by_id(&border_state.output_state, rect.id));

    let surface = compositor.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(
        &qh,
        surface,
        Layer::Overlay,
        Some("Wayutils-Screen-region"),
        selected_output.as_ref(),
    );

    let border = REGION_BORDER_WIDTH;
    let mut width = region.w + border * 2;
    let mut height = region.h + border * 2;

    let output_origin = selected_output_rect
        .map(|rect| (rect.x, rect.y))
        .unwrap_or((0, 0));
    let mut margin_top = region.y - output_origin.1 - border as i32;
    let mut margin_left = region.x - output_origin.0 - border as i32;
    if let Some(rect) = selected_output_rect {
        // Keep the surface (and so the toolbar) inside the output; matters
        // for fullscreen and edge-to-edge regions.
        (width, height, margin_top, margin_left) = clamp_overlay_to_output(
            width,
            height,
            margin_top,
            margin_left,
            rect.width,
            rect.height,
        );
    }

    layer.set_anchor(Anchor::TOP | Anchor::LEFT);
    layer.set_keyboard_interactivity(if wants_keyboard {
        // Rather than Exclusive (which would grab the keyboard away from
        // every other app system-wide for as long as the recording runs -
        // defeating the point of recording your normal desktop use), this
        // border/toolbar only receives input in its own narrow areas, so
        // the recorded desktop remains fully interactive.
        KeyboardInteractivity::OnDemand
    } else {
        KeyboardInteractivity::None
    });
    layer.set_exclusive_zone(-1);
    layer.set_margin(margin_top, 0, 0, margin_left);
    layer.set_size(width, height);

    let input_region = compositor.wl_compositor().create_region(&qh, ());
    if wants_keyboard {
        // The selected capture interior stays click-through except for the
        // compact toolbar. Keeping the toolbar inside the overlay also makes
        // it visible for fullscreen recordings.
        let (tx, ty, tw, th) = toolbar_rect(width, height);
        input_region.add(tx as i32, ty as i32, tw as i32, th as i32);
    }
    layer.wl_surface().set_input_region(Some(&input_region));
    layer.commit();

    let pool = SlotPool::new((width * height * 4) as usize, &border_state.shm)
        .context("failed to create shm pool")?;
    border_state.pool = Some(pool);
    border_state.layer = Some(layer);
    border_state.width = width;
    border_state.height = height;

    event_queue
        .roundtrip(&mut border_state)
        .context("initial roundtrip failed")?;

    ready.store(true, Ordering::Relaxed);

    let mut last_paused_flag = false;
    loop {
        if stop_flag.load(Ordering::Relaxed) || border_state.exit {
            break;
        }

        // Only react to *changes* of the external flag, so a click that has
        // just toggled the glyph isn't undone before the recorder catches up.
        let wanted = paused_flag.load(Ordering::Relaxed);
        if wanted != last_paused_flag {
            last_paused_flag = wanted;
            if wanted != border_state.paused {
                border_state.paused = wanted;
                border_state.draw(&qh);
            }
        }

        event_queue
            .dispatch_pending(&mut border_state)
            .context("failed to process Wayland events")?;

        conn.flush().ok();
        if let Some(guard) = event_queue.prepare_read() {
            let _ = guard.read();
        }

        thread::sleep(Duration::from_millis(20));
    }

    Ok(())
}

fn draw_border(canvas: &mut [u8], width: u32, height: u32) {
    let border = REGION_BORDER_WIDTH;
    let color = [
        REGION_BORDER_COLOR[2],
        REGION_BORDER_COLOR[1],
        REGION_BORDER_COLOR[0],
        REGION_BORDER_COLOR[3],
    ];

    fill_rect(canvas, width, 0, 0, width, border, color);
    fill_rect(canvas, width, 0, height - border, width, border, color);
    fill_rect(canvas, width, 0, border, border, height - border * 2, color);
    fill_rect(canvas, width, width - border, border, border, height - border * 2, color);
}

fn fill_rect(canvas: &mut [u8], canvas_width: u32, x: u32, y: u32, w: u32, h: u32, color: [u8; 4]) {
    let max_x = (x + w).min(canvas_width);
    let canvas_height = canvas.len() as u32 / (canvas_width * 4);
    let max_y = (y + h).min(canvas_height);

    for yy in y..max_y {
        let row = (yy * canvas_width * 4) as usize;
        for xx in x..max_x {
            let idx = row + (xx * 4) as usize;
            if idx + 3 < canvas.len() {
                canvas[idx] = color[0];
                canvas[idx + 1] = color[1];
                canvas[idx + 2] = color[2];
                canvas[idx + 3] = color[3];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fullscreen_surface_is_clamped_to_the_output() {
        let b = REGION_BORDER_WIDTH;
        let (w, h, top, left) =
            clamp_overlay_to_output(1920 + b * 2, 1080 + b * 2, -(b as i32), -(b as i32), 1920, 1080);
        assert_eq!((w, h, top, left), (1920, 1080, 0, 0));
    }

    #[test]
    fn inner_region_is_left_alone() {
        assert_eq!(
            clamp_overlay_to_output(404, 304, 98, 198, 1920, 1080),
            (404, 304, 98, 198)
        );
    }

    #[test]
    fn toolbar_sits_inside_the_surface_even_when_fullscreen() {
        let (w, h) = (1920, 1080);
        let (x, y, tw, th) = toolbar_rect(w, h);
        assert!(x + tw <= w && y + th <= h);
        assert_eq!(x, (w - tw) / 2, "toolbar is centred");
        assert!(tw < w / 4, "toolbar is compact, not full-width");
    }

    #[test]
    fn toolbar_hit_testing_matches_the_drawn_rect() {
        let (w, h) = (1920, 1080);
        let (x, y, tw, th) = toolbar_rect(w, h);
        assert_eq!(toolbar_button_at(w, h, x as f64 + 1.0, y as f64 + 1.0), Some(0));
        assert_eq!(
            toolbar_button_at(w, h, (x + tw / 2) as f64, (y + th / 2) as f64),
            Some(1)
        );
        assert_eq!(
            toolbar_button_at(w, h, (x + tw - 1) as f64, (y + th - 1) as f64),
            Some(2)
        );
        assert_eq!(toolbar_button_at(w, h, 5.0, 5.0), None);
        assert_eq!(toolbar_button_at(w, h, (x + tw) as f64, y as f64), None);
    }

    #[test]
    fn toolbar_survives_tiny_regions() {
        let (x, y, tw, th) = toolbar_rect(40, 20);
        assert!(x + tw <= 40 && y + th <= 20);
    }
}
