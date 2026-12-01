//! X11 / XWayland backend for Snowdrift using pure-Rust `x11rb`.
//!
//! Fixes:
//! - Proper XFixes + XShape version negotiation and post-map `SK::INPUT` setup so
//!   clicks always pass through on both X11 and XWayland (e.g. GNOME/Mutter).
//! - MIT-SHM zero-copy blitting of dirty regions (with safe chunked `put_image`
//!   fallback for remote X11 or 4K displays).
//! - Accurate top-down -> bottom-up coordinate conversion, EWMH/GTK frame window
//!   tracking, and adaptive 30/60 FPS throttling.

use std::collections::HashSet;
use std::ffi::CString;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::shape;
use x11rb::protocol::shm;
use x11rb::protocol::xfixes;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use snowdrift::geometry::{Rect, V2};
use snowdrift::simulation::{Pace, SnowSimulation, WindowSurface};
use snowdrift::software::{Ambient, DamageRect, DirtyMask, SoftwareRenderer};

use super::LinuxConfig;
use super::compositor::rects_intersect;
use super::shm::ShmBuffer;

struct Atoms {
    net_client_list_stacking: Atom,
    net_current_desktop: Atom,
    net_wm_desktop: Atom,
    net_wm_window_type: Atom,
    net_wm_window_type_desktop: Atom,
    net_wm_window_type_dock: Atom,
    net_wm_window_type_notification: Atom,
    net_wm_state: Atom,
    net_wm_state_hidden: Atom,
    net_wm_state_fullscreen: Atom,
    net_frame_extents: Atom,
    gtk_frame_extents: Atom,
    net_wm_name: Atom,
    utf8_string: Atom,
    wm_hints: Atom,
}

impl Atoms {
    fn intern(conn: &RustConnection) -> Result<Self, String> {
        let names = [
            b"_NET_CLIENT_LIST_STACKING".as_slice(),
            b"_NET_CURRENT_DESKTOP",
            b"_NET_WM_DESKTOP",
            b"_NET_WM_WINDOW_TYPE",
            b"_NET_WM_WINDOW_TYPE_DESKTOP",
            b"_NET_WM_WINDOW_TYPE_DOCK",
            b"_NET_WM_WINDOW_TYPE_NOTIFICATION",
            b"_NET_WM_STATE",
            b"_NET_WM_STATE_HIDDEN",
            b"_NET_WM_STATE_FULLSCREEN",
            b"_NET_FRAME_EXTENTS",
            b"_GTK_FRAME_EXTENTS",
            b"_NET_WM_NAME",
            b"UTF8_STRING",
            b"WM_HINTS",
        ];
        let cookies: Vec<_> = names
            .iter()
            .map(|n| conn.intern_atom(false, n).map_err(|e| format!("intern_atom failed: {e}")))
            .collect::<Result<_, _>>()?;
        let mut atoms = Vec::with_capacity(cookies.len());
        for c in cookies {
            atoms.push(c.reply().map_err(|e| format!("intern_atom reply failed: {e}"))?.atom);
        }
        Ok(Self {
            net_client_list_stacking: atoms[0],
            net_current_desktop: atoms[1],
            net_wm_desktop: atoms[2],
            net_wm_window_type: atoms[3],
            net_wm_window_type_desktop: atoms[4],
            net_wm_window_type_dock: atoms[5],
            net_wm_window_type_notification: atoms[6],
            net_wm_state: atoms[7],
            net_wm_state_hidden: atoms[8],
            net_wm_state_fullscreen: atoms[9],
            net_frame_extents: atoms[10],
            gtk_frame_extents: atoms[11],
            net_wm_name: atoms[12],
            utf8_string: atoms[13],
            wm_hints: atoms[14],
        })
    }
}

struct X11Shm {
    seg: shm::Seg,
    buf: ShmBuffer,
}

impl X11Shm {
    fn try_new(conn: &RustConnection, width: u16, height: u16) -> Option<Self> {
        let ver = shm::query_version(conn).ok()?.reply().ok()?;
        // AttachFd requires MIT-SHM >= 1.2.
        if ver.major_version < 1 || (ver.major_version == 1 && ver.minor_version < 2) {
            return None;
        }
        let byte_len = (width as usize) * (height as usize) * 4;
        let name = CString::new("snowdrift-x11").unwrap();
        let buf = ShmBuffer::new(&name, byte_len).ok()?;
        let fd_clone = buf.try_clone_fd().ok()?;
        let seg = conn.generate_id().ok()?;
        let cookie = shm::attach_fd(conn, seg, fd_clone, false).ok()?;
        if cookie.check().is_err() {
            return None;
        }
        Some(Self { seg, buf })
    }

    fn detach(self, conn: &RustConnection) {
        let _ = shm::detach(conn, self.seg);
        let _ = conn.flush();
    }
}

pub fn run(config: &LinuxConfig) {
    println!("Connecting to X11 display...");
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Failed to connect to X11 server: {e}");
            eprintln!("Make sure an X11 or XWayland display is running (DISPLAY environment variable).");
            return;
        }
    };

    let atoms = match Atoms::intern(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Failed to initialize X11 atoms: {e}");
            return;
        }
    };

    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let mut width = screen.width_in_pixels.max(1);
    let mut height = screen.height_in_pixels.max(1);
    let scale = detect_scale(&conn, screen, width);
    let refresh_hz = detect_refresh_hz(&conn, root);
    println!("Display size: {}x{} (scale {:.2}, ~{} Hz)", width, height, scale, refresh_hz);

    // Negotiate XFixes and Shape BEFORE creating/configuring click-through regions.
    let has_xfixes = xfixes::query_version(&conn, 5, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    let has_shape = shape::query_version(&conn)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    if !has_xfixes && !has_shape {
        eprintln!("Warning: neither XFixes nor XShape extension available; overlay may intercept mouse clicks.");
    }

    // Prefer a 32-bit TrueColor ARGB visual for transparent compositing.
    let (visual_id, depth) = find_argb_visual(screen);
    let colormap = conn.generate_id().unwrap();
    if depth == 32 {
        let _ = conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual_id);
    } else {
        eprintln!("Note: 32-bit ARGB visual not found (is a compositor running?); falling back to depth {depth}.");
    }

    let window = conn.generate_id().unwrap();
    let values = CreateWindowAux::new()
        .background_pixel(0)
        .border_pixel(0)
        .override_redirect(1)
        .colormap(if depth == 32 { colormap } else { 0 })
        .event_mask(EventMask::NO_EVENT)
        .do_not_propogate_mask(EventMask::NO_EVENT);

    if let Err(e) = conn.create_window(
        depth,
        window,
        root,
        0,
        0,
        width,
        height,
        0,
        WindowClass::INPUT_OUTPUT,
        visual_id,
        &values,
    ) {
        eprintln!("Failed to create overlay window: {e}");
        return;
    }

    configure_overlay_hints(&conn, window, &atoms);
    if let Err(e) = apply_click_through(&conn, window, has_xfixes, has_shape) {
        eprintln!("Warning: failed to set click-through region before map: {e}");
    }

    let _ = conn.map_window(window);
    let _ = conn.flush();

    // Re-apply input shape after mapping so XWayland applies `wl_surface.set_input_region(empty)`
    // once the Wayland surface is realized.
    if let Err(e) = apply_click_through(&conn, window, has_xfixes, has_shape) {
        eprintln!("Warning: failed to set click-through region after map: {e}");
    }
    let _ = conn.sync();

    let gc = conn.generate_id().unwrap();
    let _ = conn.create_gc(gc, window, &CreateGCAux::new().foreground(0xFF_FF_FF_FF));
    let _ = conn.flush();

    let mut shm = X11Shm::try_new(&conn, width, height);
    if shm.is_some() {
        println!("Using MIT-SHM zero-copy X11 blitting.");
    } else {
        println!("MIT-SHM unavailable; using chunked X11 PutImage.");
    }
    println!("Snowdrift is now running! Press Ctrl+C in terminal to stop.");

    let sim_w = width as f32 / scale;
    let sim_h = height as f32 / scale;
    let mut sim = SnowSimulation::new(sim_w, sim_h, config.snowfall);
    sim.thaws = config.melt;
    sim.accumulates = config.accumulate;
    sim.walls = (true, true);

    let mut renderer = SoftwareRenderer::new(width as usize, height as usize, scale);
    let mut dirty = DirtyMask::new(width as usize, height as usize);
    let mut fallback_buf = if shm.is_none() {
        vec![0u8; width as usize * height as usize * 4]
    } else {
        Vec::new()
    };

    let started = Instant::now();
    let mut last_frame = Instant::now();
    let mut last_window_poll = Instant::now() - Duration::from_secs(1);
    let mut last_size_check = Instant::now();
    let mut last_top_window: Option<Window> = None;
    let mut idle_frames = 0u32;
    let mut prev_frame_drawn = false;
    let parked = HashSet::new();
    let elsewhere = HashSet::new();

    loop {
        let now = Instant::now();
        let dt = now.duration_since(last_frame).as_secs_f32().min(0.05);
        last_frame = now;
        let elapsed_secs = now.duration_since(started).as_secs_f32() % 1000.0;

        // Periodically check for root geometry changes (screen resize / monitor layout change).
        if now.duration_since(last_size_check) >= Duration::from_millis(500) {
            last_size_check = now;
            if let Ok(cookie) = conn.get_geometry(root)
                && let Ok(geom) = cookie.reply()
                && geom.width > 0
                && geom.height > 0
                && (geom.width != width || geom.height != height)
            {
                width = geom.width;
                height = geom.height;
                let _ = conn.configure_window(
                    window,
                    &ConfigureWindowAux::new().width(width as u32).height(height as u32),
                );
                let _ = apply_click_through(&conn, window, has_xfixes, has_shape);
                if let Some(old) = shm.take() {
                    old.detach(&conn);
                }
                shm = X11Shm::try_new(&conn, width, height);
                if shm.is_none() {
                    fallback_buf.resize(width as usize * height as usize * 4, 0);
                } else {
                    fallback_buf.clear();
                }
                dirty = DirtyMask::new(width as usize, height as usize);
                renderer.resize(width as usize, height as usize, scale);
                sim.resize(width as f32 / scale, height as f32 / scale);
                prev_frame_drawn = false;
            }
        }

        let cur_sim_h = sim.height();
        let cursor = query_cursor(&conn, root, scale, cur_sim_h);

        // Throttle window enumeration and Z-order maintenance to ~10 Hz.
        if now.duration_since(last_window_poll) >= Duration::from_millis(100) {
            let poll_dt = now.duration_since(last_window_poll).as_secs_f32().min(0.25);
            last_window_poll = now;
            if config.snow_on_windows {
                let (surfaces, above_win) = query_windows(&conn, root, window, &atoms, width, height, scale);
                if let Some(top) = above_win
                    && last_top_window != Some(top)
                {
                    let _ = conn.configure_window(window, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
                    last_top_window = Some(top);
                } else if above_win.is_none() {
                    last_top_window = None;
                }
                sim.update_windows(&surfaces, poll_dt, &parked, &elsewhere, false);
            } else if let Some(top) = find_window_above(&conn, root, window)
                && last_top_window != Some(top)
            {
                let _ = conn.configure_window(window, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
                last_top_window = Some(top);
            }
        }

        let changed = sim.step(dt, cursor);
        idle_frames = if changed { 0 } else { idle_frames + 1 };
        let needs_redraw = changed || (sim.has_snow() && idle_frames % 2 == 0);

        if needs_redraw {
            if prev_frame_drawn && shm.is_some() {
                // Ensure the X server finished reading the previous SHM blit before modifying it.
                let _ = conn.sync();
            }

            let dmg = if let Some(shm_state) = shm.as_mut() {
                renderer.render(&sim, shm_state.buf.as_mut_slice(), &mut dirty, Ambient::default(), elapsed_secs)
            } else {
                renderer.render(&sim, &mut fallback_buf, &mut dirty, Ambient::default(), elapsed_secs)
            };

            if let Some(d) = dmg {
                if let Some(shm_state) = shm.as_ref() {
                    let _ = shm::put_image(
                        &conn,
                        window,
                        gc,
                        width,
                        height,
                        d.x,
                        d.y,
                        d.width,
                        d.height,
                        d.x as i16,
                        d.y as i16,
                        depth,
                        ImageFormat::Z_PIXMAP.into(),
                        false,
                        shm_state.seg,
                        0,
                    );
                } else {
                    put_image_chunked(&conn, window, gc, width, depth, &fallback_buf, d);
                }
                let _ = conn.flush();
                prev_frame_drawn = true;
            } else {
                prev_frame_drawn = false;
            }
        }

        // Drain any non-blocking X11 events so connection buffers never accumulate.
        while let Ok(Some(_)) = conn.poll_for_event() {}

        let target_ms = match sim.pace() {
            Pace::Calm => 33,
            Pace::Lively | Pace::Interactive => (1000 / refresh_hz.clamp(60, 120)) as u64,
        };
        let elapsed = now.elapsed();
        if let Some(remaining) = Duration::from_millis(target_ms).checked_sub(elapsed) {
            std::thread::sleep(remaining);
        }
    }
}

fn find_argb_visual(screen: &Screen) -> (Visualid, u8) {
    for d in &screen.allowed_depths {
        if d.depth == 32 {
            if let Some(vis) = d.visuals.iter().find(|v| v.class == VisualClass::TRUE_COLOR).or_else(|| d.visuals.first()) {
                return (vis.visual_id, 32);
            }
        }
    }
    (screen.root_visual, screen.root_depth)
}

fn configure_overlay_hints(conn: &RustConnection, window: Window, atoms: &Atoms) {
    let _ = conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING, b"Snowdrift");
    let _ = conn.change_property8(PropMode::REPLACE, window, atoms.net_wm_name, atoms.utf8_string, b"Snowdrift");
    let _ = conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_CLASS, AtomEnum::STRING, b"snowdrift\0Snowdrift\0");

    // WM_HINTS: InputHint (bit 0) = 1, input = 0 (never accept keyboard focus).
    let wm_hints: [u32; 9] = [1, 0, 1, 0, 0, 0, 0, 0, 0];
    let _ = conn.change_property32(PropMode::REPLACE, window, atoms.wm_hints, atoms.wm_hints, &wm_hints);

    let win_types = [atoms.net_wm_window_type_notification];
    let _ = conn.change_property32(PropMode::REPLACE, window, atoms.net_wm_window_type, AtomEnum::ATOM, &win_types);
}

fn apply_click_through(conn: &RustConnection, window: Window, has_xfixes: bool, has_shape: bool) -> Result<(), String> {
    if has_xfixes {
        let region = conn.generate_id().map_err(|e| format!("generate_id: {e}"))?;
        xfixes::create_region(conn, region, &[])
            .map_err(|e| format!("xfixes create_region: {e}"))?
            .check()
            .map_err(|e| format!("xfixes create_region check: {e}"))?;
        xfixes::set_window_shape_region(conn, window, shape::SK::INPUT, 0, 0, region)
            .map_err(|e| format!("xfixes set_window_shape_region: {e}"))?
            .check()
            .map_err(|e| format!("xfixes set_window_shape_region check: {e}"))?;
        let _ = xfixes::destroy_region(conn, region);
    }
    if has_shape {
        shape::rectangles(conn, shape::SO::SET, shape::SK::INPUT, ClipOrdering::UNSORTED, window, 0, 0, &[])
            .map_err(|e| format!("shape rectangles: {e}"))?
            .check()
            .map_err(|e| format!("shape rectangles check: {e}"))?;
    }
    let _ = conn.flush();
    Ok(())
}

fn detect_scale(conn: &RustConnection, screen: &Screen, width: u16) -> f32 {
    if width <= 2560 {
        return 1.0;
    }
    if let Ok(cookie) = conn.get_property(false, screen.root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, 0, 65536)
        && let Ok(reply) = cookie.reply()
    {
        let text = String::from_utf8_lossy(&reply.value);
        for line in text.lines() {
            if let Some(val) = line.strip_prefix("Xft.dpi:")
                && let Ok(dpi) = val.trim().parse::<f32>()
                && dpi >= 120.0
            {
                return (dpi / 96.0).clamp(1.0, 3.0);
            }
        }
    }
    if screen.width_in_millimeters > 0 {
        let dpi = width as f32 / (screen.width_in_millimeters as f32 / 25.4);
        if dpi >= 144.0 {
            return (dpi / 96.0).round().clamp(1.0, 3.0);
        }
    }
    1.0
}

fn detect_refresh_hz(conn: &RustConnection, root: Window) -> u32 {
    if randr::query_version(conn, 1, 5).ok().and_then(|c| c.reply().ok()).is_some()
        && let Some(res) = randr::get_screen_resources_current(conn, root).ok().and_then(|c| c.reply().ok())
    {
        for &crtc in &res.crtcs {
            if let Some(info) = randr::get_crtc_info(conn, crtc, res.config_timestamp).ok().and_then(|c| c.reply().ok())
                && info.mode != 0
                && let Some(mode) = res.modes.iter().find(|m| m.id == info.mode)
                && mode.htotal > 0
                && mode.vtotal > 0
                && mode.dot_clock > 0
            {
                let hz = mode.dot_clock / (mode.htotal as u32 * mode.vtotal as u32);
                if (30..=240).contains(&hz) {
                    return hz;
                }
            }
        }
    }
    60
}

fn query_cursor(conn: &RustConnection, root: Window, scale: f32, sim_h: f32) -> V2 {
    if let Ok(cookie) = conn.query_pointer(root)
        && let Ok(ptr) = cookie.reply()
    {
        return V2::new(ptr.root_x as f32 / scale, sim_h - ptr.root_y as f32 / scale);
    }
    V2::new(-10_000.0, -10_000.0)
}

fn find_window_above(conn: &RustConnection, root: Window, overlay_window: Window) -> Option<Window> {
    let children = conn.query_tree(root).ok()?.reply().ok()?.children;
    find_window_above_in_tree(conn, &children, overlay_window)
}

fn find_window_above_in_tree(conn: &RustConnection, tree_children: &[Window], overlay_window: Window) -> Option<Window> {
    let ov_pos = tree_children.iter().position(|&w| w == overlay_window)?;
    let above_cookies: Vec<_> = tree_children[ov_pos + 1..]
        .iter()
        .filter_map(|&w| Some((w, conn.get_window_attributes(w).ok()?)))
        .collect();
    for (w, cookie) in above_cookies {
        if let Ok(attrs) = cookie.reply()
            && attrs.map_state == MapState::VIEWABLE
            && attrs.class == WindowClass::INPUT_OUTPUT
            && !attrs.override_redirect
        {
            return Some(w);
        }
    }
    None
}

fn query_windows(
    conn: &RustConnection,
    root: Window,
    overlay_window: Window,
    atoms: &Atoms,
    screen_w: u16,
    screen_h: u16,
    scale: f32,
) -> (Vec<WindowSurface>, Option<Window>) {
    let sim_w = screen_w as f32 / scale;
    let sim_h = screen_h as f32 / scale;

    let tree_children = conn
        .query_tree(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.children)
        .unwrap_or_default();

    let ewmh_list: Vec<Window> = conn
        .get_property(false, root, atoms.net_client_list_stacking, AtomEnum::WINDOW, 0, 4096)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default();

    let current_desktop: Option<u32> = conn
        .get_property(false, root, atoms.net_current_desktop, AtomEnum::CARDINAL, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().and_then(|mut it| it.next()));

    let above_win = find_window_above_in_tree(conn, &tree_children, overlay_window);

    let candidates: Vec<Window> = if !ewmh_list.is_empty() {
        ewmh_list.into_iter().rev().filter(|&w| w != overlay_window).collect()
    } else {
        tree_children.into_iter().rev().filter(|&w| w != overlay_window).collect()
    };

    if candidates.is_empty() {
        return (Vec::new(), above_win);
    }

    // Pipeline X11 queries for all candidate windows in one batch.
    struct Pending<'a> {
        win: Window,
        attrs: x11rb::cookie::Cookie<'a, RustConnection, GetWindowAttributesReply>,
        geom: x11rb::cookie::Cookie<'a, RustConnection, GetGeometryReply>,
        trans: x11rb::cookie::Cookie<'a, RustConnection, TranslateCoordinatesReply>,
        wtype: x11rb::cookie::Cookie<'a, RustConnection, GetPropertyReply>,
        wstate: x11rb::cookie::Cookie<'a, RustConnection, GetPropertyReply>,
        wdesk: x11rb::cookie::Cookie<'a, RustConnection, GetPropertyReply>,
        net_ext: x11rb::cookie::Cookie<'a, RustConnection, GetPropertyReply>,
        gtk_ext: x11rb::cookie::Cookie<'a, RustConnection, GetPropertyReply>,
    }

    let pending: Vec<Pending> = candidates
        .into_iter()
        .take(128)
        .filter_map(|win| {
            Some(Pending {
                win,
                attrs: conn.get_window_attributes(win).ok()?,
                geom: conn.get_geometry(win).ok()?,
                trans: conn.translate_coordinates(win, root, 0, 0).ok()?,
                wtype: conn.get_property(false, win, atoms.net_wm_window_type, AtomEnum::ATOM, 0, 16).ok()?,
                wstate: conn.get_property(false, win, atoms.net_wm_state, AtomEnum::ATOM, 0, 32).ok()?,
                wdesk: conn.get_property(false, win, atoms.net_wm_desktop, AtomEnum::CARDINAL, 0, 1).ok()?,
                net_ext: conn.get_property(false, win, atoms.net_frame_extents, AtomEnum::CARDINAL, 0, 4).ok()?,
                gtk_ext: conn.get_property(false, win, atoms.gtk_frame_extents, AtomEnum::CARDINAL, 0, 4).ok()?,
            })
        })
        .collect();

    let mut blockers: Vec<Rect> = Vec::new();
    let mut surfaces = Vec::new();

    for p in pending {
        let Ok(attrs) = p.attrs.reply() else { continue };
        if attrs.map_state != MapState::VIEWABLE || attrs.class != WindowClass::INPUT_OUTPUT || attrs.override_redirect {
            continue;
        }
        if let Some(cur_desk) = current_desktop
            && let Ok(wdesk) = p.wdesk.reply()
            && let Some(win_desk) = wdesk.value32().and_then(|mut it| it.next())
            && win_desk != cur_desk
            && win_desk != 0xFFFF_FFFF
        {
            continue;
        }

        if let Ok(wtype) = p.wtype.reply()
            && let Some(mut types) = wtype.value32()
            && types.any(|a| a == atoms.net_wm_window_type_desktop || a == atoms.net_wm_window_type_dock)
        {
            continue;
        }
        if let Ok(wstate) = p.wstate.reply()
            && let Some(mut states) = wstate.value32()
            && states.any(|a| a == atoms.net_wm_state_hidden || a == atoms.net_wm_state_fullscreen)
        {
            continue;
        }

        let Ok(geom) = p.geom.reply() else { continue };
        let Ok(trans) = p.trans.reply() else { continue };
        let mut wx = trans.dst_x as i32;
        let mut wy = trans.dst_y as i32;
        let mut ww = geom.width as i32;
        let mut wh = geom.height as i32;

        // Expand reparented client bounds by WM frame extents, or trim CSD drop shadows by GTK extents.
        if let Ok(ext) = p.net_ext.reply()
            && let Some(vals) = ext.value32()
        {
            let e: Vec<i32> = vals.take(4).map(|v| v as i32).collect();
            if e.len() == 4 {
                wx -= e[0];
                wy -= e[2];
                ww += e[0] + e[1];
                wh += e[2] + e[3];
            }
        }
        if let Ok(ext) = p.gtk_ext.reply()
            && let Some(vals) = ext.value32()
        {
            let e: Vec<i32> = vals.take(4).map(|v| v as i32).collect();
            if e.len() == 4 {
                wx += e[0];
                wy += e[2];
                ww -= e[0] + e[1];
                wh -= e[2] + e[3];
            }
        }

        if ww <= 0 || wh <= 0 {
            continue;
        }

        let frame = Rect {
            x: wx as f32 / scale,
            y: (screen_h as f32 - (wy + wh) as f32) / scale,
            width: ww as f32 / scale,
            height: wh as f32 / scale,
        };

        let room_above = (wy as f32 / scale) >= 6.0 && frame.max_y() < sim_h;
        let on_screen = frame.max_x() > 0.0 && frame.min_x() < sim_w && frame.max_y() > 0.0;
        let fills_screen = frame.width * frame.height >= sim_w * sim_h * 0.9;
        if room_above && on_screen && !fills_screen && frame.width >= 80.0 && frame.height >= 40.0 {
            let radius = 8.0f32.min(frame.width * 0.5).min(frame.height * 0.5);
            let region = Rect { x: frame.x, y: frame.max_y() - radius, width: frame.width, height: 40.0 + radius };
            surfaces.push(WindowSurface {
                id: p.win as isize,
                frame,
                blockers: blockers.iter().filter(|b| rects_intersect(b, &region)).copied().collect(),
                corner_radius: radius,
                corner_exponent: 2.0,
            });
        }
        blockers.push(frame);
    }

    (surfaces, above_win)
}

fn put_image_chunked(
    conn: &RustConnection,
    window: Window,
    gc: Gcontext,
    width: u16,
    depth: u8,
    buffer: &[u8],
    dmg: DamageRect,
) {
    let stride = width as usize * 4;
    if stride == 0 || dmg.height == 0 {
        return;
    }
    let max_req = (conn.setup().maximum_request_length as usize).saturating_mul(4).saturating_sub(256);
    let chunk_bytes = max_req.clamp(stride, 256 * 1024);
    let rows_per_chunk = (chunk_bytes / stride).max(1);

    let y_start = dmg.y as usize;
    let y_end = (dmg.y as usize + dmg.height as usize).min(buffer.len() / stride);
    let mut y = y_start;
    while y < y_end {
        let chunk_rows = (y_end - y).min(rows_per_chunk);
        let byte_start = y * stride;
        let byte_end = (y + chunk_rows) * stride;
        let _ = conn.put_image(
            ImageFormat::Z_PIXMAP,
            window,
            gc,
            width,
            chunk_rows as u16,
            0,
            y as i16,
            0,
            depth,
            &buffer[byte_start..byte_end],
        );
        y += chunk_rows;
    }
}
