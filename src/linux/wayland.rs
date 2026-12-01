//! Native Wayland backend using pure-Rust `wayland-client` and `zwlr_layer_shell_v1`.
//!
//! Creates a transparent, click-through (`set_input_region` with an empty `wl_region`)
//! `Layer::Overlay` surface on each Wayland output. Falls back cleanly to X11/XWayland
//! when the compositor does not advertise `zwlr_layer_shell_v1` (such as GNOME/Mutter).

use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{Anchor, Event as LayerSurfaceEvent, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use snowdrift::geometry::V2;
use snowdrift::simulation::{Pace, SnowSimulation};
use snowdrift::software::{Ambient, DirtyMask, SoftwareRenderer};

use super::LinuxConfig;
use super::compositor::{CompositorIpc, GlobalWindow, surfaces_for_output};
use super::shm::ShmBuffer;

pub enum FallbackReason {
    NotWayland(String),
    NoLayerShell,
    Fatal(String),
}

struct ShmSlot {
    shm: ShmBuffer,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    busy: Arc<AtomicBool>,
    dirty: DirtyMask,
    width: usize,
    height: usize,
}

impl ShmSlot {
    fn new(shm_global: &wl_shm::WlShm, qh: &QueueHandle<WaylandState>, width: usize, height: usize, idx: usize) -> Result<Self, String> {
        let stride = width * 4;
        let byte_len = stride * height;
        let name = CString::new(format!("snowdrift-wl-{idx}")).unwrap();
        let shm = ShmBuffer::new(&name, byte_len)?;
        let pool = shm_global.create_pool(shm.fd(), byte_len as i32, qh, ());
        let busy = Arc::new(AtomicBool::new(false));
        let buffer = pool.create_buffer(0, width as i32, height as i32, stride as i32, wl_shm::Format::Argb8888, qh, busy.clone());
        Ok(Self {
            shm,
            pool,
            buffer,
            busy,
            dirty: DirtyMask::new(width, height),
            width,
            height,
        })
    }
}

impl Drop for ShmSlot {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

struct Overlay {
    output_name: u32,
    output: Option<wl_output::WlOutput>,
    output_x: f32,
    output_y: f32,
    refresh_hz: u32,
    surface: wl_surface::WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    width: usize,
    height: usize,
    configured: bool,
    needs_commit: bool,
    closed: bool,
    frame_pending: bool,
    idle_frames: u32,
    sim: Option<SnowSimulation>,
    renderer: SoftwareRenderer,
    slots: [Option<ShmSlot>; 2],
    next_slot: usize,
    last_presented_dirty: DirtyMask,
}

impl Overlay {
    fn new(
        output_name: u32,
        output: Option<wl_output::WlOutput>,
        compositor: &wl_compositor::WlCompositor,
        layer_shell: &ZwlrLayerShellV1,
        qh: &QueueHandle<WaylandState>,
    ) -> Self {
        let surface = compositor.create_surface(qh, ());
        let layer_surface = layer_shell.get_layer_surface(
            &surface,
            output.as_ref(),
            Layer::Overlay,
            "snowdrift".to_string(),
            qh,
            output_name,
        );
        layer_surface.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer_surface.set_size(0, 0);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
        apply_click_through(compositor, &surface, qh);
        surface.commit();

        Self {
            output_name,
            output,
            output_x: 0.0,
            output_y: 0.0,
            refresh_hz: 60,
            surface,
            layer_surface,
            width: 0,
            height: 0,
            configured: false,
            needs_commit: false,
            closed: false,
            frame_pending: false,
            idle_frames: 0,
            sim: None,
            renderer: SoftwareRenderer::new(0, 0, 1.0),
            slots: [None, None],
            next_slot: 0,
            last_presented_dirty: DirtyMask::default(),
        }
    }

    fn resize(&mut self, width: usize, height: usize, config: &LinuxConfig) {
        if width == 0 || height == 0 {
            return;
        }
        let changed = self.width != width || self.height != height;
        self.width = width;
        self.height = height;
        self.configured = true;

        if changed {
            self.slots = [None, None];
            self.last_presented_dirty.resize(width, height);
            self.last_presented_dirty.mark_all();
            self.renderer.resize(width, height, 1.0);
        }

        match &mut self.sim {
            Some(sim) => sim.resize(width as f32, height as f32),
            None => {
                let mut sim = SnowSimulation::new(width as f32, height as f32, config.snowfall);
                sim.thaws = config.melt;
                sim.accumulates = config.accumulate;
                sim.walls = (true, true);
                self.sim = Some(sim);
            }
        }
    }

    fn acquire_free_slot(&mut self, shm_global: &wl_shm::WlShm, qh: &QueueHandle<WaylandState>) -> Result<usize, String> {
        for offset in 0..2 {
            let idx = (self.next_slot + offset) % 2;
            let needs_alloc = match &self.slots[idx] {
                None => true,
                Some(slot) => slot.width != self.width || slot.height != self.height,
            };
            if needs_alloc {
                self.slots[idx] = Some(ShmSlot::new(shm_global, qh, self.width, self.height, idx)?);
                self.next_slot = (idx + 1) % 2;
                return Ok(idx);
            }
            if let Some(slot) = &self.slots[idx]
                && !slot.busy.load(Ordering::Acquire)
            {
                self.next_slot = (idx + 1) % 2;
                return Ok(idx);
            }
        }
        Err("all wl_shm buffers currently busy".to_string())
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.slots = [None, None];
        self.layer_surface.destroy();
        self.surface.destroy();
        if let Some(output) = self.output.take()
            && output.version() >= 3
        {
            output.release();
        }
    }
}

struct WaylandState {
    compositor: Option<wl_compositor::WlCompositor>,
    layer_shell: Option<ZwlrLayerShellV1>,
    overlays: Vec<Overlay>,
    has_argb8888: bool,
    config: LinuxConfig,
}

impl WaylandState {
    fn overlay_mut(&mut self, output_name: u32) -> Option<&mut Overlay> {
        self.overlays.iter_mut().find(|o| o.output_name == output_name)
    }

    fn add_output(&mut self, output_name: u32, output: wl_output::WlOutput, qh: &QueueHandle<Self>) {
        if self.overlays.iter().any(|o| o.output_name == output_name) {
            return;
        }
        if let (Some(compositor), Some(layer_shell)) = (&self.compositor, &self.layer_shell) {
            // Remove placeholder unpinned overlay if a real wl_output is now present.
            self.overlays.retain(|o| o.output.is_some());
            self.overlays.push(Overlay::new(output_name, Some(output), compositor, layer_shell, qh));
        }
    }

    fn remove_output(&mut self, output_name: u32) {
        self.overlays.retain(|o| o.output_name != output_name);
    }
}

fn apply_click_through(compositor: &wl_compositor::WlCompositor, surface: &wl_surface::WlSurface, qh: &QueueHandle<WaylandState>) {
    let empty_region = compositor.create_region(qh, ());
    surface.set_input_region(Some(&empty_region));
    empty_region.destroy();
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } => {
                if interface == "wl_output" {
                    let output: wl_output::WlOutput = registry.bind(name, version.min(4), qh, name);
                    state.add_output(name, output, qh);
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.remove_output(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for WaylandState {
    fn event(state: &mut Self, _proxy: &wl_shm::WlShm, event: wl_shm::Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let wl_shm::Event::Format { format: WEnum::Value(wl_shm::Format::Argb8888) } = event {
            state.has_argb8888 = true;
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for WaylandState {
    fn event(_state: &mut Self, _proxy: &wl_buffer::WlBuffer, event: wl_buffer::Event, busy: &Arc<AtomicBool>, _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = event {
            busy.store(false, Ordering::Release);
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for WaylandState {
    fn event(state: &mut Self, _proxy: &wl_output::WlOutput, event: wl_output::Event, output_name: &u32, _conn: &Connection, _qh: &QueueHandle<Self>) {
        let Some(overlay) = state.overlay_mut(*output_name) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                overlay.output_x = x as f32;
                overlay.output_y = y as f32;
            }
            wl_output::Event::Mode { flags: WEnum::Value(flags), refresh, .. } => {
                if flags.contains(wl_output::Mode::Current) && refresh > 0 {
                    overlay.refresh_hz = ((refresh + 500) / 1000).clamp(30, 144) as u32;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, u32> for WaylandState {
    fn event(state: &mut Self, _proxy: &wl_callback::WlCallback, event: wl_callback::Event, output_name: &u32, _conn: &Connection, _qh: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event
            && let Some(overlay) = state.overlay_mut(*output_name)
        {
            overlay.frame_pending = false;
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for WaylandState {
    fn event(
        state: &mut Self,
        layer_surface: &ZwlrLayerSurfaceV1,
        event: LayerSurfaceEvent,
        output_name: &u32,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let config = state.config.clone();
        let compositor = state.compositor.clone();
        let Some(overlay) = state.overlay_mut(*output_name) else {
            return;
        };
        match event {
            LayerSurfaceEvent::Configure { serial, width, height } => {
                if let Some(ref comp) = compositor {
                    apply_click_through(comp, &overlay.surface, qh);
                }
                layer_surface.ack_configure(serial);
                overlay.resize(width as usize, height as usize, &config);
                overlay.frame_pending = false;
                overlay.needs_commit = true;
            }
            LayerSurfaceEvent::Closed => {
                overlay.closed = true;
            }
            _ => {}
        }
    }
}

delegate_noop!(WaylandState: ignore wl_compositor::WlCompositor);
delegate_noop!(WaylandState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WaylandState: ignore wl_surface::WlSurface);
delegate_noop!(WaylandState: ignore wl_region::WlRegion);
delegate_noop!(WaylandState: ignore ZwlrLayerShellV1);

pub fn try_run(config: &LinuxConfig) -> Result<(), FallbackReason> {
    let conn = Connection::connect_to_env().map_err(|e| FallbackReason::NotWayland(format!("{e}")))?;
    let (globals, mut event_queue) = registry_queue_init::<WaylandState>(&conn).map_err(|e| FallbackReason::NotWayland(format!("{e}")))?;
    let qh = event_queue.handle();

    let layer_shell = globals
        .bind::<ZwlrLayerShellV1, _, _>(&qh, 1..=4, ())
        .map_err(|_| FallbackReason::NoLayerShell)?;
    let compositor = globals
        .bind::<wl_compositor::WlCompositor, _, _>(&qh, 1..=6, ())
        .map_err(|e| FallbackReason::Fatal(format!("wl_compositor unavailable: {e}")))?;
    let shm = globals
        .bind::<wl_shm::WlShm, _, _>(&qh, 1..=1, ())
        .map_err(|e| FallbackReason::Fatal(format!("wl_shm unavailable: {e}")))?;

    let mut state = WaylandState {
        compositor: Some(compositor.clone()),
        layer_shell: Some(layer_shell.clone()),
        overlays: Vec::new(),
        has_argb8888: false,
        config: config.clone(),
    };

    // Bind all currently available outputs.
    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" {
            let output: wl_output::WlOutput = globals.registry().bind(global.name, global.version.min(4), &qh, global.name);
            state.add_output(global.name, output, &qh);
        }
    }
    if state.overlays.is_empty() {
        state.overlays.push(Overlay::new(0, None, &compositor, &layer_shell, &qh));
    }

    // Wait for initial wl_output properties, wl_shm formats, and layer_surface configure.
    event_queue
        .roundtrip(&mut state)
        .map_err(|e| FallbackReason::Fatal(format!("Wayland roundtrip failed: {e}")))?;
    event_queue
        .roundtrip(&mut state)
        .map_err(|e| FallbackReason::Fatal(format!("Wayland configure roundtrip failed: {e}")))?;

    if !state.has_argb8888 {
        return Err(FallbackReason::Fatal("Wayland compositor does not advertise ARGB8888 wl_shm format".to_string()));
    }

    let ipc = CompositorIpc::detect();
    if ipc.is_available() {
        println!("Native Wayland overlay active (wlr-layer-shell + compositor IPC).");
    } else {
        println!("Native Wayland overlay active (wlr-layer-shell).");
    }
    println!("Snowdrift is now running! Press Ctrl+C in terminal to stop.");

    let started = Instant::now();
    let mut last_frame = Instant::now();
    let mut last_window_poll = Instant::now() - Duration::from_secs(1);
    let mut cached_windows: Vec<GlobalWindow> = Vec::new();
    let parked = Default::default();
    let elsewhere = Default::default();

    loop {
        if let Err(e) = event_queue.dispatch_pending(&mut state) {
            return Err(FallbackReason::Fatal(format!("Wayland dispatch failed: {e}")));
        }
        let had_closed = state.overlays.iter().any(|o| o.closed);
        state.overlays.retain(|o| !o.closed);
        if state.overlays.is_empty() {
            if had_closed {
                return Ok(());
            }
            // All outputs were temporarily unplugged; wait for a new wl_output global.
            wait_wayland_or_sleep(&conn, &mut event_queue, &mut state, Duration::from_millis(200))?;
            continue;
        }

        let now = Instant::now();
        let dt = now.duration_since(last_frame).as_secs_f32().min(0.05);
        last_frame = now;
        let elapsed_secs = (now.duration_since(started).as_secs_f32()) % 1000.0;

        let global_cursor = if ipc.is_available() { ipc.cursor_pos() } else { None };
        let poll_windows_now = config.snow_on_windows && ipc.is_available() && now.duration_since(last_window_poll) >= Duration::from_millis(120);
        if poll_windows_now {
            if let Some(windows) = ipc.windows() {
                cached_windows = windows;
            }
            last_window_poll = now;
        }

        update_output_walls(&mut state.overlays);

        let mut fastest_pace = Pace::Calm;
        let mut max_hz = 60u32;

        for idx in 0..state.overlays.len() {
            if !state.overlays[idx].configured || state.overlays[idx].width == 0 || state.overlays[idx].height == 0 {
                continue;
            }

            let out_x = state.overlays[idx].output_x;
            let out_y = state.overlays[idx].output_y;
            let out_w = state.overlays[idx].width as f32;
            let out_h = state.overlays[idx].height as f32;
            max_hz = max_hz.max(state.overlays[idx].refresh_hz);

            let local_cursor = match global_cursor {
                Some(c) if c.x >= out_x && c.x < out_x + out_w && c.y >= out_y && c.y < out_y + out_h => {
                    V2::new(c.x - out_x, out_h - (c.y - out_y))
                }
                _ => V2::new(-10_000.0, -10_000.0),
            };

            let surfaces = if poll_windows_now {
                Some(surfaces_for_output(&cached_windows, out_x, out_y, out_w, out_h))
            } else {
                None
            };

            let overlay = &mut state.overlays[idx];
            let Some(sim) = overlay.sim.as_mut() else { continue };
            if let Some(ref s) = surfaces {
                sim.update_windows(s, 0.12, &parked, &elsewhere, false);
            }
            let changed = sim.step(dt, local_cursor);
            match sim.pace() {
                Pace::Interactive => fastest_pace = Pace::Interactive,
                Pace::Lively if fastest_pace == Pace::Calm => fastest_pace = Pace::Lively,
                _ => {}
            }

            overlay.idle_frames = if changed { 0 } else { overlay.idle_frames + 1 };
            let needs_redraw = overlay.needs_commit || changed || (sim.has_snow() && overlay.idle_frames % 2 == 0);
            if !needs_redraw || (overlay.frame_pending && !overlay.needs_commit) {
                continue;
            }

            let Ok(slot_idx) = overlay.acquire_free_slot(&shm, &qh) else {
                continue;
            };
            let output_name = overlay.output_name;
            let mut slot = overlay.slots[slot_idx].take().unwrap();
            let sim_ref = overlay.sim.as_ref().unwrap();
            let _buf_dmg = overlay.renderer.render(sim_ref, slot.shm.as_mut_slice(), &mut slot.dirty, Ambient::default(), elapsed_secs);
            let dmg = overlay.renderer.union_damage_with(&overlay.last_presented_dirty);
            overlay.renderer.copy_current_dirty_into(&mut overlay.last_presented_dirty);

            slot.busy.store(true, Ordering::Release);
            overlay.surface.attach(Some(&slot.buffer), 0, 0);
            if overlay.surface.version() >= 3 {
                overlay.surface.set_buffer_scale(1);
            }
            if let Some(d) = dmg {
                if overlay.surface.version() >= 4 {
                    overlay.surface.damage_buffer(d.x as i32, d.y as i32, d.width as i32, d.height as i32);
                } else {
                    overlay.surface.damage(d.x as i32, d.y as i32, d.width as i32, d.height as i32);
                }
            }
            overlay.surface.frame(&qh, output_name);
            overlay.frame_pending = true;
            overlay.needs_commit = false;
            overlay.surface.commit();
            overlay.slots[slot_idx] = Some(slot);
        }

        if let Err(e) = conn.flush() {
            return Err(FallbackReason::Fatal(format!("Wayland flush failed: {e}")));
        }

        let target_ms = match fastest_pace {
            Pace::Calm => 33,
            Pace::Lively | Pace::Interactive => (1000 / max_hz.clamp(60, 120)) as u64,
        };
        let elapsed = now.elapsed();
        if let Some(remaining) = Duration::from_millis(target_ms).checked_sub(elapsed) {
            wait_wayland_or_sleep(&conn, &mut event_queue, &mut state, remaining)?;
        }
    }
}

fn update_output_walls(overlays: &mut [Overlay]) {
    let bounds: Vec<(f32, f32, f32, f32)> = overlays
        .iter()
        .map(|o| (o.output_x, o.output_y, o.width as f32, o.height as f32))
        .collect();
    for (idx, overlay) in overlays.iter_mut().enumerate() {
        let Some(sim) = overlay.sim.as_mut() else { continue };
        let (ox, oy, ow, oh) = bounds[idx];
        let has_left = bounds
            .iter()
            .enumerate()
            .any(|(j, &(x, y, w, h))| j != idx && y < oy + oh && y + h > oy && (x + w - ox).abs() <= 2.0);
        let has_right = bounds
            .iter()
            .enumerate()
            .any(|(j, &(x, y, _w, h))| j != idx && y < oy + oh && y + h > oy && (x - (ox + ow)).abs() <= 2.0);
        sim.walls = (!has_left, !has_right);
    }
}

fn wait_wayland_or_sleep(
    conn: &Connection,
    event_queue: &mut wayland_client::EventQueue<WaylandState>,
    state: &mut WaylandState,
    timeout: Duration,
) -> Result<(), FallbackReason> {
    if let Some(guard) = conn.prepare_read() {
        let mut pfd = [PollFd::new(conn, PollFlags::IN)];
        let ts = Timespec {
            tv_sec: timeout.as_secs() as i64,
            tv_nsec: timeout.subsec_nanos() as i64,
        };
        match poll(&mut pfd, Some(&ts)) {
            Ok(n) if n > 0 => {
                if let Err(e) = guard.read() {
                    return Err(FallbackReason::Fatal(format!("Wayland socket read failed: {e}")));
                }
                event_queue
                    .dispatch_pending(state)
                    .map_err(|e| FallbackReason::Fatal(format!("Wayland dispatch failed: {e}")))?;
            }
            _ => {
                drop(guard);
            }
        }
    } else {
        let _ = event_queue.dispatch_pending(state);
        std::thread::sleep(timeout.min(Duration::from_millis(4)));
    }
    Ok(())
}
