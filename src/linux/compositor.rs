//! Optional compositor IPC helpers for Wayland compositors (Hyprland / Sway)
//! that expose global cursor coordinates and open window geometry.

use std::collections::HashSet;
use std::env;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use snowdrift::geometry::{Rect, V2};
use snowdrift::simulation::WindowSurface;

#[derive(Clone, Debug)]
pub struct GlobalWindow {
    pub id: isize,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

pub enum CompositorIpc {
    Hyprland(PathBuf),
    None,
}

impl CompositorIpc {
    pub fn detect() -> Self {
        if let Ok(sig) = env::var("HYPRLAND_INSTANCE_SIGNATURE")
            && !sig.is_empty()
        {
            let candidates = [
                env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("hypr").join(&sig).join(".socket.sock")),
                Some(PathBuf::from("/tmp/hypr").join(&sig).join(".socket.sock")),
            ];
            for path in candidates.into_iter().flatten() {
                if path.exists() {
                    return Self::Hyprland(path);
                }
            }
        }
        Self::None
    }

    pub fn is_available(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub fn cursor_pos(&self) -> Option<V2> {
        match self {
            Self::Hyprland(sock) => {
                let raw = hypr_request(sock, b"cursorpos")?;
                parse_hypr_cursor(&raw)
            }
            Self::None => None,
        }
    }

    pub fn windows(&self) -> Option<Vec<GlobalWindow>> {
        match self {
            Self::Hyprland(sock) => {
                let monitors = hypr_request(sock, b"j/monitors")?;
                let active_ws = parse_hypr_active_workspaces(&monitors);
                let clients = hypr_request(sock, b"j/clients")?;
                Some(parse_hypr_clients(&clients, &active_ws))
            }
            Self::None => None,
        }
    }
}

/// Converts global top-down desktop windows into local bottom-up `WindowSurface`s
/// for an output positioned at `(out_x, out_y)` with logical size `(out_w, out_h)`.
pub fn surfaces_for_output(windows: &[GlobalWindow], out_x: f32, out_y: f32, out_w: f32, out_h: f32) -> Vec<WindowSurface> {
    let mut blockers: Vec<Rect> = Vec::new();
    let mut surfaces = Vec::new();

    for w in windows {
        let lx = w.x - out_x;
        let ly_top = w.y - out_y;
        if lx + w.width <= 0.0 || lx >= out_w || ly_top + w.height <= 0.0 || ly_top >= out_h {
            continue;
        }
        let frame = Rect {
            x: lx,
            y: out_h - (ly_top + w.height),
            width: w.width,
            height: w.height,
        };
        let room_above = ly_top >= 6.0 && frame.max_y() < out_h;
        let fills_screen = frame.width * frame.height >= out_w * out_h * 0.9;
        if room_above && !fills_screen && frame.width >= 80.0 && frame.height >= 40.0 {
            let radius = 8.0f32.min(frame.width * 0.5).min(frame.height * 0.5);
            let region = Rect { x: frame.x, y: frame.max_y() - radius, width: frame.width, height: 40.0 + radius };
            surfaces.push(WindowSurface {
                id: w.id,
                frame,
                blockers: blockers.iter().filter(|b| rects_intersect(b, &region)).copied().collect(),
                corner_radius: radius,
                corner_exponent: 2.0,
            });
        }
        blockers.push(frame);
    }

    surfaces
}

pub fn rects_intersect(a: &Rect, b: &Rect) -> bool {
    a.min_x() < b.max_x() && a.max_x() > b.min_x() && a.min_y() < b.max_y() && a.max_y() > b.min_y()
}

fn hypr_request(path: &PathBuf, cmd: &[u8]) -> Option<String> {
    let mut stream = UnixStream::connect(path).ok()?;
    let timeout = Some(Duration::from_millis(8));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    stream.write_all(cmd).ok()?;
    let mut out = String::new();
    stream.read_to_string(&mut out).ok()?;
    Some(out)
}

fn parse_hypr_cursor(raw: &str) -> Option<V2> {
    let (x_str, y_str) = raw.trim().split_once(',')?;
    let x = x_str.trim().parse::<f32>().ok()?;
    let y = y_str.trim().parse::<f32>().ok()?;
    Some(V2::new(x, y))
}

fn parse_hypr_active_workspaces(json: &str) -> HashSet<i64> {
    let mut active = HashSet::new();
    for obj in split_top_level_objects(json) {
        if let Some(ws_block) = find_json_object(obj, "\"activeWorkspace\"")
            && let Some(id) = find_json_i64(ws_block, "\"id\"")
        {
            active.insert(id);
        }
    }
    active
}

fn parse_hypr_clients(json: &str, active_workspaces: &HashSet<i64>) -> Vec<GlobalWindow> {
    let mut floating = Vec::new();
    let mut tiled = Vec::new();
    for obj in split_top_level_objects(json) {
        if find_json_bool(obj, "\"mapped\"") != Some(true) {
            continue;
        }
        if find_json_bool(obj, "\"hidden\"") == Some(true) {
            continue;
        }
        if find_json_i64(obj, "\"fullscreen\"").unwrap_or(0) != 0 {
            continue;
        }
        if !active_workspaces.is_empty()
            && let Some(ws_block) = find_json_object(obj, "\"workspace\"")
            && let Some(ws_id) = find_json_i64(ws_block, "\"id\"")
            && !active_workspaces.contains(&ws_id)
        {
            continue;
        }
        let Some((x, y)) = find_json_pair(obj, "\"at\"") else { continue };
        let Some((w, h)) = find_json_pair(obj, "\"size\"") else { continue };
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        let id = find_json_hex_or_hash(obj, "\"address\"").unwrap_or((floating.len() + tiled.len()) as isize + 1);
        let win = GlobalWindow { id, x, y, width: w, height: h };
        if find_json_bool(obj, "\"floating\"") == Some(true) {
            floating.push(win);
        } else {
            tiled.push(win);
        }
    }
    // Floating windows sit above tiled windows in Hyprland, so place them first for front-to-back occlusion.
    floating.extend(tiled);
    floating
}

fn split_top_level_objects(json: &str) -> Vec<&str> {
    let mut objects = Vec::new();
    let mut depth = 0usize;
    let mut start = None;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in json.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some(s) = start.take()
                {
                    objects.push(&json[s..=idx]);
                }
            }
            _ => {}
        }
    }
    objects
}

fn find_json_value_start<'a>(obj: &'a str, key: &str) -> Option<&'a str> {
    let bytes = obj.as_bytes();
    let key_bytes = key.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'"' => {
                if depth == 1 && bytes[i..].starts_with(key_bytes) {
                    let after_key = obj[i + key_bytes.len()..].trim_start();
                    if let Some(rest) = after_key.strip_prefix(':') {
                        return Some(rest.trim_start());
                    }
                }
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn find_json_object<'a>(obj: &'a str, key: &str) -> Option<&'a str> {
    let val = find_json_value_start(obj, key)?;
    if !val.starts_with('{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in val.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&val[..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_json_bool(obj: &str, key: &str) -> Option<bool> {
    let val = find_json_value_start(obj, key)?;
    if val.starts_with("true") {
        Some(true)
    } else if val.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn find_json_i64(obj: &str, key: &str) -> Option<i64> {
    let val = find_json_value_start(obj, key)?;
    let end = val.find(|c: char| !c.is_ascii_digit() && c != '-').unwrap_or(val.len());
    val[..end].parse::<i64>().ok()
}

fn find_json_pair(obj: &str, key: &str) -> Option<(f32, f32)> {
    let val = find_json_value_start(obj, key)?;
    let open = val.strip_prefix('[')?;
    let close = open.find(']')?;
    let (a, b) = open[..close].split_once(',')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

fn find_json_hex_or_hash(obj: &str, key: &str) -> Option<isize> {
    let val = find_json_value_start(obj, key)?;
    let s = val.strip_prefix('"')?;
    let end = s.find('"')?;
    let raw = &s[..end];
    if let Some(hex) = raw.strip_prefix("0x") {
        isize::from_str_radix(hex, 16).ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hyprland_clients_ignoring_title_decoys() {
        let monitors = r#"[{"id":0,"activeWorkspace":{"id":2,"name":"2"}}]"#;
        let active = parse_hypr_active_workspaces(monitors);
        assert!(active.contains(&2));

        let clients = r#"[
            {
                "address": "0x55a10",
                "mapped": true,
                "hidden": false,
                "at": [100, 120],
                "size": [800, 600],
                "workspace": {"id": 2, "name": "2"},
                "floating": false,
                "title": "\"hidden\": true \"fullscreen\": 1",
                "fullscreen": 0
            },
            {
                "address": "0x55a20",
                "mapped": true,
                "hidden": false,
                "at": [200, 200],
                "size": [400, 300],
                "workspace": {"id": 2, "name": "2"},
                "floating": true,
                "title": "floating",
                "fullscreen": 0
            },
            {
                "address": "0x55a30",
                "mapped": true,
                "hidden": false,
                "at": [0, 0],
                "size": [1920, 1080],
                "workspace": {"id": 3, "name": "3"},
                "floating": false,
                "fullscreen": 0
            }
        ]"#;
        let wins = parse_hypr_clients(clients, &active);
        assert_eq!(wins.len(), 2);
        // Floating window comes first for front-to-back blockers.
        assert_eq!(wins[0].id, 0x55a20);
        assert_eq!(wins[1].id, 0x55a10);

        let surfaces = surfaces_for_output(&wins, 0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(surfaces.len(), 2);
        assert_eq!(surfaces[0].blockers.len(), 0);
        assert_eq!(surfaces[1].blockers.len(), 1);
    }
}
