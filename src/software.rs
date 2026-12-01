//! CPU software renderer for Snowdrift (Linux X11 / Wayland).
//!
//! Faithfully reproduces `shaders.hlsl` in premultiplied BGRA8888 (`[B, G, R, A]`)
//! with bottom-up simulation to top-down pixel coordinate conversion, soft radial
//! falloff, motion streaks, tumbling snow lumps, shaded snowdrifts with rounded
//! corners and glints, and dirty-tile clearing for low CPU overhead.

use crate::simulation::{COLUMN_WIDTH, PileLayer, SnowSimulation, Sprite};

/// Size in pixels of each dirty-tracking tile (power of two for fast shifts).
pub const TILE_SIZE: usize = 32;

/// Ambient lighting and shadow tint for the snow scene.
#[derive(Clone, Copy, Debug)]
pub struct Ambient {
    pub light: [f32; 3],
    pub shadow_tint: [f32; 4],
}

impl Default for Ambient {
    fn default() -> Self {
        Self { light: [1.0, 1.0, 1.0], shadow_tint: [0.0, 0.0, 0.0, 0.0] }
    }
}

/// Axis-aligned pixel rectangle `[x, y, width, height]` describing modified regions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Per-buffer tile dirtiness mask so multi-buffered surfaces (e.g. Wayland)
/// only clear tiles touched the last time that specific buffer was drawn.
#[derive(Clone, Debug, Default)]
pub struct DirtyMask {
    width: usize,
    height: usize,
    tiles_x: usize,
    tiles_y: usize,
    tiles: Vec<bool>,
}

impl DirtyMask {
    pub fn new(width: usize, height: usize) -> Self {
        let mut mask = Self::default();
        mask.resize(width, height);
        mask
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        self.tiles_x = width.div_ceil(TILE_SIZE);
        self.tiles_y = height.div_ceil(TILE_SIZE);
        self.tiles.clear();
        self.tiles.resize(self.tiles_x * self.tiles_y, false);
    }

    pub fn mark_rect(&mut self, min_x: usize, min_y: usize, max_x: usize, max_y: usize) {
        if self.width == 0 || self.height == 0 || min_x > max_x || min_y > max_y {
            return;
        }
        let tx0 = (min_x / TILE_SIZE).min(self.tiles_x.saturating_sub(1));
        let tx1 = (max_x / TILE_SIZE).min(self.tiles_x.saturating_sub(1));
        let ty0 = (min_y / TILE_SIZE).min(self.tiles_y.saturating_sub(1));
        let ty1 = (max_y / TILE_SIZE).min(self.tiles_y.saturating_sub(1));
        for ty in ty0..=ty1 {
            let row = ty * self.tiles_x;
            self.tiles[row + tx0..=row + tx1].fill(true);
        }
    }

    pub fn mark_all(&mut self) {
        self.tiles.fill(true);
    }

    /// Zeroes only the pixels inside tiles marked dirty in `self`, then clears the mask.
    pub fn clear_buffer(&mut self, buffer: &mut [u8]) {
        if self.width == 0 || self.height == 0 || buffer.len() < self.width * self.height * 4 {
            return;
        }
        let stride = self.width * 4;
        for ty in 0..self.tiles_y {
            let row_tile_base = ty * self.tiles_x;
            let py_start = ty * TILE_SIZE;
            let py_end = (py_start + TILE_SIZE).min(self.height);

            // Coalesce horizontally adjacent dirty tiles into one contiguous fill per row.
            let mut tx = 0;
            while tx < self.tiles_x {
                if !self.tiles[row_tile_base + tx] {
                    tx += 1;
                    continue;
                }
                let start_tx = tx;
                while tx < self.tiles_x && self.tiles[row_tile_base + tx] {
                    self.tiles[row_tile_base + tx] = false;
                    tx += 1;
                }
                let byte_start = start_tx * TILE_SIZE * 4;
                let byte_end = (tx * TILE_SIZE * 4).min(stride);
                for py in py_start..py_end {
                    let row_off = py * stride;
                    buffer[row_off + byte_start..row_off + byte_end].fill(0);
                }
            }
        }
    }

    /// Computes a tight bounding damage rectangle covering the union of `self` and `other`.
    pub fn union_bounds(&self, other: &DirtyMask) -> Option<DamageRect> {
        if self.width == 0 || self.height == 0 || self.tiles.len() != other.tiles.len() {
            return None;
        }
        let mut min_tx = self.tiles_x;
        let mut max_tx = 0usize;
        let mut min_ty = self.tiles_y;
        let mut max_ty = 0usize;
        let mut any = false;

        for ty in 0..self.tiles_y {
            let base = ty * self.tiles_x;
            for tx in 0..self.tiles_x {
                if self.tiles[base + tx] || other.tiles[base + tx] {
                    any = true;
                    min_tx = min_tx.min(tx);
                    max_tx = max_tx.max(tx);
                    min_ty = min_ty.min(ty);
                    max_ty = max_ty.max(ty);
                }
            }
        }

        if !any {
            return None;
        }

        let x = (min_tx * TILE_SIZE) as u16;
        let y = (min_ty * TILE_SIZE) as u16;
        let x2 = ((max_tx + 1) * TILE_SIZE).min(self.width);
        let y2 = ((max_ty + 1) * TILE_SIZE).min(self.height);
        Some(DamageRect { x, y, width: (x2 - x as usize) as u16, height: (y2 - y as usize) as u16 })
    }
}

/// Stateful CPU snow renderer with reusable scratch buffers and dirty-tile tracking.
pub struct SoftwareRenderer {
    width: usize,
    height: usize,
    scale: f32,
    sprites: Vec<Sprite>,
    heights: Vec<f32>,
    prev_dirty: DirtyMask,
    current_dirty: DirtyMask,
}

impl SoftwareRenderer {
    pub fn new(width: usize, height: usize, scale: f32) -> Self {
        let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
        Self {
            width,
            height,
            scale,
            sprites: Vec::new(),
            heights: Vec::new(),
            prev_dirty: DirtyMask::new(width, height),
            current_dirty: DirtyMask::new(width, height),
        }
    }

    pub fn resize(&mut self, width: usize, height: usize, scale: f32) {
        self.width = width;
        self.height = height;
        self.scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
        self.prev_dirty.resize(width, height);
        self.current_dirty.resize(width, height);
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn current_dirty(&self) -> &DirtyMask {
        &self.current_dirty
    }

    /// Computes damage covering both `other` and the tiles drawn in the most recent `render`.
    pub fn union_damage_with(&self, other: &DirtyMask) -> Option<DamageRect> {
        self.current_dirty.union_bounds(other)
    }

    /// Copies the tiles drawn in the most recent `render` into `dst`.
    pub fn copy_current_dirty_into(&self, dst: &mut DirtyMask) {
        dst.resize(self.width, self.height);
        dst.tiles.copy_from_slice(&self.current_dirty.tiles);
    }

    /// Clears previously dirtied tiles in `buffer` using `buffer_dirty`, renders the
    /// simulation's snow piles and sprites into `buffer` (premultiplied BGRA8888),
    /// and updates `buffer_dirty` for the next pass on this buffer.
    ///
    /// Returns the damaged screen rectangle covering both cleared old content and
    /// newly drawn content on this buffer, or `None` if nothing was visible before or now.
    pub fn render(
        &mut self,
        sim: &SnowSimulation,
        buffer: &mut [u8],
        buffer_dirty: &mut DirtyMask,
        ambient: Ambient,
        time: f32,
    ) -> Option<DamageRect> {
        let required = self.width.saturating_mul(self.height).saturating_mul(4);
        if self.width == 0 || self.height == 0 || buffer.len() < required {
            return None;
        }
        buffer_dirty.resize(self.width, self.height);
        self.prev_dirty.resize(self.width, self.height);
        self.prev_dirty.tiles.copy_from_slice(&buffer_dirty.tiles);

        buffer_dirty.clear_buffer(buffer);
        self.current_dirty.tiles.fill(false);

        let column_count = sim.column_count();
        if self.heights.len() < column_count {
            self.heights.resize(column_count, 0.0);
        }
        let piles = sim.write_layers(&mut self.heights[..column_count]);
        for pile in &piles {
            draw_pile(
                buffer,
                self.width,
                self.height,
                sim.height(),
                self.scale,
                &self.heights,
                pile,
                ambient,
                time,
                &mut self.current_dirty,
            );
        }

        let sprite_count = sim.sprite_count();
        if sprite_count > 0 {
            if self.sprites.len() < sprite_count {
                self.sprites.resize(sprite_count, Sprite::default());
            }
            let written = sim.write_sprites(&mut self.sprites[..sprite_count]);
            for sprite in &self.sprites[..written] {
                draw_sprite(
                    buffer,
                    self.width,
                    self.height,
                    sim.height(),
                    self.scale,
                    sprite,
                    ambient.light,
                    time,
                    &mut self.current_dirty,
                );
            }
        }

        buffer_dirty.tiles.copy_from_slice(&self.current_dirty.tiles);
        self.prev_dirty.union_bounds(&self.current_dirty)
    }
}

#[inline]
fn fract(x: f32) -> f32 {
    x - x.floor()
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let span = edge1 - edge0;
    if span.abs() <= 1e-6 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / span).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn hash2(px: f32, py: f32) -> f32 {
    let mut x = fract(px * 123.34);
    let mut y = fract(py * 456.21);
    let d = x * (x + 45.32) + y * (y + 45.32);
    x += d;
    y += d;
    fract(x * y)
}

#[inline]
fn height_at(heights: &[f32], start: usize, count: usize, x: f32) -> f32 {
    let f = x / COLUMN_WIDTH - 0.5;
    let base = f.floor();
    let max_idx = count.saturating_sub(1) as isize;
    let i = (base as isize).clamp(0, max_idx) as usize;
    let j = (i + 1).min(count - 1);
    let t = (f - base).clamp(0.0, 1.0);
    lerp(heights[start + i], heights[start + j], t)
}

/// Premultiplied `src-over` blend into BGRA8888 `[B, G, R, A]`.
/// `sr, sg, sb` are non-premultiplied linear-ish RGB in `[0, 1]`; `sa` is alpha in `[0, 1]`.
#[inline(always)]
fn blend_pixel(pixel: &mut [u8], sr: f32, sg: f32, sb: f32, sa: f32) {
    let a = (sa.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    if a == 0 {
        return;
    }
    let af = a as f32;
    let b = (sb.clamp(0.0, 1.0) * af + 0.5) as u32;
    let g = (sg.clamp(0.0, 1.0) * af + 0.5) as u32;
    let r = (sr.clamp(0.0, 1.0) * af + 0.5) as u32;

    let da = pixel[3] as u32;
    if da == 0 {
        pixel[0] = b.min(a) as u8;
        pixel[1] = g.min(a) as u8;
        pixel[2] = r.min(a) as u8;
        pixel[3] = a as u8;
        return;
    }

    let inv_a = 255 - a;
    // Exact round-to-nearest division by 255 for 0..=65025: (x + 128 + ((x + 128) >> 8)) >> 8.
    let db = pixel[0] as u32 * inv_a + 128;
    let dg = pixel[1] as u32 * inv_a + 128;
    let dr = pixel[2] as u32 * inv_a + 128;
    let d_a = da * inv_a + 128;

    pixel[0] = (b + ((db + (db >> 8)) >> 8)).min(255) as u8;
    pixel[1] = (g + ((dg + (dg >> 8)) >> 8)).min(255) as u8;
    pixel[2] = (r + ((dr + (dr >> 8)) >> 8)).min(255) as u8;
    pixel[3] = (a + ((d_a + (d_a >> 8)) >> 8)).min(255) as u8;
}

#[allow(clippy::too_many_arguments)]
fn draw_pile(
    buffer: &mut [u8],
    width: usize,
    height: usize,
    sim_height: f32,
    scale: f32,
    heights: &[f32],
    pile: &PileLayer<'_>,
    ambient: Ambient,
    time: f32,
    dirty: &mut DirtyMask,
) {
    if pile.count == 0
        || pile.offset + 2 * pile.count > heights.len()
        || !pile.origin.x.is_finite()
        || !pile.origin.y.is_finite()
    {
        return;
    }
    let layer_w = pile.count as f32 * COLUMN_WIDTH;
    let px_min = (pile.origin.x * scale).floor().max(0.0) as isize;
    let px_max = ((pile.origin.x + layer_w) * scale).ceil().min(width as isize as f32 - 1.0) as isize;
    if px_min > px_max {
        return;
    }

    let w_isize = width as isize;
    let h_isize = height as isize;
    let shadow_tint_a = ambient.shadow_tint[3];
    let shadow = [
        lerp(0.72, ambient.shadow_tint[0], shadow_tint_a),
        lerp(0.78, ambient.shadow_tint[1], shadow_tint_a),
        lerp(0.88, ambient.shadow_tint[2], shadow_tint_a),
    ];
    let surface = [
        lerp(0.925, (ambient.shadow_tint[0] * 1.18).min(1.0), shadow_tint_a * 0.2),
        lerp(0.94, (ambient.shadow_tint[1] * 1.18).min(1.0), shadow_tint_a * 0.2),
        lerp(0.965, (ambient.shadow_tint[2] * 1.18).min(1.0), shadow_tint_a * 0.2),
    ];

    let mut active_occluders = [[0.0f32; 4]; 16];
    let occluder_slice = &pile.occluders[..pile.occluders.len().min(16)];

    let mut touched_min_x = width;
    let mut touched_max_x = 0usize;
    let mut touched_min_y = height;
    let mut touched_max_y = 0usize;
    let mut any_drawn = false;

    for px in px_min.max(0)..=px_max.min(w_isize - 1) {
        let world_x = (px as f32 + 0.5) / scale;
        let local_x = world_x - pile.origin.x;
        let level = height_at(heights, pile.offset, pile.count, local_x);
        let bed = height_at(heights, pile.offset + pile.count, pile.count, local_x);
        if !level.is_finite() || !bed.is_finite() || level <= bed + 0.001 {
            continue;
        }

        // Convert simulation Y bounds [bed - margin, level + margin] to top-down screen rows.
        let top_sim_y = pile.origin.y + level + 0.5 / scale;
        let bot_sim_y = pile.origin.y + bed - 0.5 / scale;
        let py_min = ((sim_height - top_sim_y) * scale - 0.5).floor().max(0.0) as isize;
        let py_max = ((sim_height - bot_sim_y) * scale - 0.5).ceil().min((h_isize - 1) as f32) as isize;
        if py_min > py_max || py_max < 0 || py_min >= h_isize {
            continue;
        }
        let py_start = py_min.max(0) as usize;
        let py_end = py_max.min(h_isize - 1) as usize;

        let mut occ_count = 0usize;
        for o in occluder_slice {
            if world_x >= o[0] && world_x < o[2] {
                active_occluders[occ_count] = *o;
                occ_count += 1;
            }
        }

        let slope = (height_at(heights, pile.offset, pile.count, local_x + 2.0)
            - height_at(heights, pile.offset, pile.count, local_x - 2.0))
            * 0.25;
        let lit = (0.5 * slope + 1.0) / ((slope * slope + 1.0).sqrt() * 1.118_034);
        let edge_fade = ((level - bed) / 0.75).clamp(0.0, 1.0);
        let px_u = px as usize;
        let px_f = px as f32;

        for py in py_start..=py_end {
            let world_y = sim_height - (py as f32 + 0.5) / scale;
            if occ_count > 0 && active_occluders[..occ_count].iter().any(|o| world_y >= o[1] && world_y < o[3]) {
                continue;
            }

            let local_y = world_y - pile.origin.y;
            let depth = level - local_y;
            let coverage = (depth * scale + 0.5).clamp(0.0, 1.0)
                * ((local_y - bed) * scale + 0.5).clamp(0.0, 1.0)
                * edge_fade;
            if coverage <= 0.002 {
                continue;
            }

            let shade = ((1.0 - (-depth / 30.0).exp()) * 0.32 + (1.0 - lit) * 0.6 * (-depth / 5.0).exp()).clamp(0.0, 1.0);
            let highlight = (-depth * 0.9).exp() * 0.6;
            let py_f = py as f32;
            let grain_noise = (hash2(px_f, py_f) - 0.5) * 0.02;

            let mut r = lerp(lerp(surface[0], shadow[0], shade), 0.975, highlight) + grain_noise;
            let mut g = lerp(lerp(surface[1], shadow[1], shade), 0.982, highlight) + grain_noise;
            let mut b = lerp(lerp(surface[2], shadow[2], shade), 0.995, highlight) + grain_noise;

            let seed = hash2((px_f * 0.5).floor() + 31.7, (py_f * 0.5).floor() + 31.7);
            if seed > 0.992 {
                let s = (time * (0.6 + seed * 1.8) + seed * 90.0).sin().clamp(0.0, 1.0);
                let s2 = s * s;
                let s4 = s2 * s2;
                let s8 = s4 * s4;
                let twinkle = (s8 * s8) * s8 * s4;
                let glint = twinkle * (-depth / 7.0).exp();
                r = lerp(r, 1.0, glint);
                g = lerp(g, 1.0, glint);
                b = lerp(b, 1.0, glint);
            }

            let idx = (py * width + px_u) * 4;
            blend_pixel(
                &mut buffer[idx..idx + 4],
                r * ambient.light[0],
                g * ambient.light[1],
                b * ambient.light[2],
                coverage,
            );

            any_drawn = true;
            touched_min_x = touched_min_x.min(px_u);
            touched_max_x = touched_max_x.max(px_u);
            touched_min_y = touched_min_y.min(py);
            touched_max_y = touched_max_y.max(py);
        }
    }

    if any_drawn {
        dirty.mark_rect(touched_min_x, touched_min_y, touched_max_x, touched_max_y);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_sprite(
    buffer: &mut [u8],
    width: usize,
    height: usize,
    sim_height: f32,
    scale: f32,
    s: &Sprite,
    light: [f32; 3],
    time: f32,
    dirty: &mut DirtyMask,
) {
    if !s.position.x.is_finite()
        || !s.position.y.is_finite()
        || !s.size.is_finite()
        || !s.alpha.is_finite()
        || s.size <= 0.0
        || s.alpha <= 0.0
    {
        return;
    }

    let pixels = s.size * scale;
    let travel_x = if s.velocity.x.is_finite() { s.velocity.x * 0.018 } else { 0.0 };
    let travel_y = if s.velocity.y.is_finite() { s.velocity.y * 0.018 } else { 0.0 };
    let travel_len = (travel_x * travel_x + travel_y * travel_y).sqrt();
    let max_smear = s.size * if s.lump > 0.0 { 1.2 } else { 2.2 };
    let smear = travel_len.min(max_smear);
    let (streak_x, streak_y, streak_len) = if smear > 0.25 && travel_len > 1e-6 {
        let k = (smear * scale) / travel_len;
        (travel_x * k, travel_y * k, smear * scale)
    } else {
        (0.0, 0.0, 0.0)
    };

    let alpha_base = s.alpha * (pixels / 2.0).min(1.0) * pixels / (pixels + streak_len * 0.6).max(0.001);
    if alpha_base < 0.002 {
        return;
    }

    // Prevent sub-pixel flakes from blinking out between pixel centers while keeping area energy accurate.
    let radius_px = (pixels * 0.5).max(0.85);
    let inv_radius = 1.0 / radius_px;
    let reach = if s.lump > 0.0 { 1.35 } else { 1.0 };

    let cx = s.position.x * scale;
    let cy = (sim_height - s.position.y) * scale;
    let half_x = streak_x * 0.5;
    let half_y = streak_y * 0.5;
    let half_w = radius_px * reach + half_x.abs() + 0.5;
    let half_h = radius_px * reach + half_y.abs() + 0.5;

    let min_x = (cx - half_w).floor();
    let max_x = (cx + half_w).ceil();
    let min_y = (cy - half_h).floor();
    let max_y = (cy + half_h).ceil();

    let w_f = width as f32;
    let h_f = height as f32;
    if max_x < 0.0 || max_y < 0.0 || min_x >= w_f || min_y >= h_f {
        return;
    }

    let min_xi = (min_x as isize).max(0);
    let max_xi = (max_x as isize).min(width as isize - 1);
    let min_yi = (min_y as isize).max(0);
    let max_yi = (max_y as isize).min(height as isize - 1);
    if min_xi > max_xi || min_yi > max_yi {
        return;
    }

    let x0 = min_xi as usize;
    let x1 = max_xi as usize;
    let y0 = min_yi as usize;
    let y1 = max_yi as usize;
    dirty.mark_rect(x0, y0, x1, y1);

    let edge0 = lerp(0.6, 0.0, s.soft.clamp(0.0, 1.0));
    let span = half_x * half_x + half_y * half_y;
    let has_streak = span > 0.0;
    let has_lump = s.lump > 0.0;
    let has_tint = s.tint_amount > 0.0;
    let tint_a = s.tint_amount.clamp(0.0, 1.0);
    let spin = if has_lump { time * (s.lump - 0.5) * 9.0 + s.lump * 40.0 } else { 0.0 };
    let r_max_sq = (radius_px * reach) * (radius_px * reach);

    if !has_streak && !has_lump {
        // Fast path for the vast majority of falling snowflakes: soft shaded circle.
        for py in y0..=y1 {
            let dy = cy - (py as f32 + 0.5);
            let dy_sq = dy * dy;
            let row_off = py * width * 4;
            for px in x0..=x1 {
                let dx = (px as f32 + 0.5) - cx;
                let dist_sq = dx * dx + dy_sq;
                if dist_sq >= r_max_sq {
                    continue;
                }
                let r = dist_sq.sqrt() * inv_radius;
                let a = (1.0 - smoothstep(edge0, 1.0, r)) * alpha_base;
                if a < 0.002 {
                    continue;
                }
                let rim_t = (smoothstep(0.35, 1.0, r) * 0.65).clamp(0.0, 1.0);
                let mut cr = lerp(0.965, 0.62, rim_t);
                let mut cg = lerp(0.975, 0.67, rim_t);
                let mut cb = lerp(0.995, 0.77, rim_t);
                if has_tint {
                    cr = lerp(cr, s.tint[0], tint_a);
                    cg = lerp(cg, s.tint[1], tint_a);
                    cb = lerp(cb, s.tint[2], tint_a);
                }
                let idx = row_off + px * 4;
                blend_pixel(&mut buffer[idx..idx + 4], cr * light[0], cg * light[1], cb * light[2], a);
            }
        }
        return;
    }

    // Full shader path for streaked grains and irregular tumbling snow lumps.
    for py in y0..=y1 {
        let dy_up = cy - (py as f32 + 0.5);
        let row_off = py * width * 4;
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5) - cx;
            let t = if has_streak {
                ((dx * half_x + dy_up * half_y) / span).clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let qx = dx - half_x * t;
            let qy = dy_up - half_y * t;
            let mut r = (qx * qx + qy * qy).sqrt() * inv_radius;
            let mut shading = 0.0;
            if has_lump {
                let angle = qy.atan2(qx) + spin;
                let wobble = 1.0
                    + 0.14 * (3.0 * angle).sin()
                    + 0.08 * (5.0 * angle + s.lump * 21.0).sin()
                    + 0.05 * (2.0 * angle + s.lump * 9.0).sin();
                r /= wobble.max(0.2);
                shading = ((qx * 0.45 - qy * 0.6) * inv_radius).clamp(0.0, 1.0) * 0.4;
            }
            if r >= 1.0 {
                continue;
            }
            let head = if has_streak {
                let u = (t * 0.5 + 0.5).clamp(0.0, 1.0);
                0.15 + 0.85 * (u * u.sqrt())
            } else {
                1.0
            };
            let a = (1.0 - smoothstep(edge0, 1.0, r)) * alpha_base * head;
            if a < 0.002 {
                continue;
            }
            let rim_t = (smoothstep(0.35, 1.0, r) * 0.65 + shading).clamp(0.0, 1.0);
            let mut cr = lerp(0.965, 0.62, rim_t);
            let mut cg = lerp(0.975, 0.67, rim_t);
            let mut cb = lerp(0.995, 0.77, rim_t);
            if has_tint {
                cr = lerp(cr, s.tint[0], tint_a);
                cg = lerp(cg, s.tint[1], tint_a);
                cb = lerp(cb, s.tint[2], tint_a);
            }
            let idx = row_off + px * 4;
            blend_pixel(&mut buffer[idx..idx + 4], cr * light[0], cg * light[1], cb * light[2], a);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::V2;
    use crate::simulation::{Snowfall, WindowSurface};
    use std::collections::HashSet;

    #[test]
    fn handles_offscreen_and_degenerate_sprites_without_panic() {
        let mut buf = vec![0u8; 128 * 128 * 4];
        let mut dirty = DirtyMask::new(128, 128);

        let extreme_sprites = [
            Sprite { position: V2::new(-50.0, -50.0), size: 6.0, alpha: 0.9, ..Sprite::default() },
            Sprite { position: V2::new(-2.0, 200.0), size: 10.0, alpha: 0.8, ..Sprite::default() },
            Sprite { position: V2::new(500.0, 50.0), size: 8.0, alpha: 1.0, ..Sprite::default() },
            Sprite { position: V2::new(f32::NAN, 10.0), size: 4.0, alpha: 1.0, ..Sprite::default() },
            Sprite { position: V2::new(64.0, 64.0), size: 0.0, alpha: 1.0, ..Sprite::default() },
            Sprite {
                position: V2::new(64.0, 64.0),
                velocity: V2::new(-800.0, -1200.0),
                size: 8.0,
                alpha: 0.95,
                soft: 0.2,
                lump: 0.6,
                ..Sprite::default()
            },
        ];

        for s in &extreme_sprites {
            draw_sprite(&mut buf, 128, 128, 128.0, 1.0, s, [1.0; 3], 1.5, &mut dirty);
        }
        // Only the last sprite at (64, 64) should have produced visible premultiplied pixels.
        let center_idx = (64 * 128 + 64) * 4;
        assert!(buf[center_idx + 3] > 0);
        assert!(buf[center_idx] <= buf[center_idx + 3]);
    }

    #[test]
    fn renders_soft_circular_premultiplied_flake_not_a_square() {
        let mut buf = vec![0u8; 64 * 64 * 4];
        let mut dirty = DirtyMask::new(64, 64);
        // Simulation y=48 in a 64px high canvas maps to screen y = 64 - 48 = 16 (near top!).
        let sprite = Sprite {
            position: V2::new(32.0, 48.0),
            velocity: V2::ZERO,
            size: 16.0,
            alpha: 0.5,
            soft: 0.8,
            ..Sprite::default()
        };
        draw_sprite(&mut buf, 64, 64, 64.0, 1.0, &sprite, [1.0; 3], 0.0, &mut dirty);

        // Center at screen (32, 16) is bright and premultiplied (RGB <= A).
        let center = (16 * 64 + 32) * 4;
        assert!(buf[center + 3] > 100 && buf[center + 3] <= 132);
        assert!(buf[center] <= buf[center + 3]);
        assert!(buf[center + 1] <= buf[center + 3]);
        assert!(buf[center + 2] <= buf[center + 3]);

        // Corners of bounding box (32 +/- 7, 16 +/- 7) must be completely transparent (circular!).
        let corner = (9 * 64 + 25) * 4;
        assert_eq!(&buf[corner..corner + 4], &[0, 0, 0, 0]);

        // Bottom half (screen y = 48) must be untouched, confirming top-down Y conversion.
        let bottom = (48 * 64 + 32) * 4;
        assert_eq!(&buf[bottom..bottom + 4], &[0, 0, 0, 0]);
    }

    #[test]
    fn dirty_tile_clearing_matches_full_clear_and_draws_piles() {
        let mut sim = SnowSimulation::new(320.0, 200.0, Snowfall::Heavy);
        let none = HashSet::new();
        let win = WindowSurface {
            id: 1,
            frame: crate::geometry::Rect { x: 60.0, y: 40.0, width: 160.0, height: 80.0 },
            blockers: Vec::new(),
            corner_radius: 8.0,
            corner_exponent: 2.0,
        };
        sim.update_windows(&[win], 0.1, &none, &none, false);
        for _ in 0..300 {
            sim.step(1.0 / 60.0, V2::new(-1000.0, -1000.0));
        }

        let mut renderer = SoftwareRenderer::new(320, 200, 1.0);
        let mut buf_dirty = vec![0u8; 320 * 200 * 4];
        let mut mask = DirtyMask::new(320, 200);
        renderer.render(&sim, &mut buf_dirty, &mut mask, Ambient::default(), 1.0);

        // Advance simulation several frames and verify incremental clear equals fresh clear.
        for frame in 0..10 {
            sim.step(1.0 / 60.0, V2::new(100.0 + frame as f32 * 5.0, 20.0));
            let dmg = renderer.render(&sim, &mut buf_dirty, &mut mask, Ambient::default(), 1.0 + frame as f32 * 0.016);
            assert!(dmg.is_some());
        }

        let mut fresh_buf = vec![0u8; 320 * 200 * 4];
        let mut fresh_mask = DirtyMask::new(320, 200);
        renderer.render(&sim, &mut fresh_buf, &mut fresh_mask, Ambient::default(), 1.0 + 9.0 * 0.016);

        assert_eq!(buf_dirty, fresh_buf, "dirty-tile clearing left stale pixels");

        // Verify ground snow pile exists at bottom row and all pixels maintain premultiplied invariant.
        let bottom_row_has_snow = (0..320).any(|x| buf_dirty[(198 * 320 + x) * 4 + 3] > 0);
        assert!(bottom_row_has_snow, "expected snow drift along bottom of screen");
        for px in buf_dirty.chunks_exact(4) {
            assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3], "unpremultiplied pixel {px:?}");
        }
    }

    #[test]
    fn damage_rect_covers_cleared_old_pixels() {
        let mut renderer = SoftwareRenderer::new(256, 256, 1.0);
        let mut buf = vec![0u8; 256 * 256 * 4];
        let mut mask = DirtyMask::new(256, 256);

        let mut sim = SnowSimulation::new(256.0, 256.0, Snowfall::Steady);
        for _ in 0..120 {
            sim.step(1.0 / 60.0, V2::new(-1000.0, -1000.0));
        }
        let dmg1 = renderer.render(&sim, &mut buf, &mut mask, Ambient::default(), 0.0);
        assert!(dmg1.is_some());

        // Turn off snow and blow away all snow, then confirm next render returns damage covering cleared tiles.
        sim.set_snowfall(Snowfall::Off);
        sim.blow_away(1.0, false);
        for _ in 0..300 {
            sim.step(1.0 / 60.0, V2::new(-1000.0, -1000.0));
        }
        let dmg2 = renderer.render(&sim, &mut buf, &mut mask, Ambient::default(), 1.0);
        assert!(dmg2.is_some(), "damage must include tiles cleared from previous frame");
        assert!(buf.iter().all(|&b| b == 0), "buffer must be completely clear once snow is gone");

        // Subsequent render with zero snow produces None.
        let dmg3 = renderer.render(&sim, &mut buf, &mut mask, Ambient::default(), 2.0);
        assert!(dmg3.is_none());
    }

    #[test]
    #[ignore]
    fn render_cost_1080p() {
        let mut sim = SnowSimulation::new(1920.0, 1080.0, Snowfall::Heavy);
        let none = HashSet::new();
        let win = WindowSurface {
            id: 1,
            frame: crate::geometry::Rect { x: 200.0, y: 300.0, width: 900.0, height: 500.0 },
            blockers: Vec::new(),
            corner_radius: 8.0,
            corner_exponent: 2.0,
        };
        sim.update_windows(&[win], 0.1, &none, &none, false);
        for _ in 0..1800 {
            sim.step(1.0 / 60.0, V2::new(-1000.0, -1000.0));
        }
        let mut renderer = SoftwareRenderer::new(1920, 1080, 1.0);
        let mut buf = vec![0u8; 1920 * 1080 * 4];
        let mut mask = DirtyMask::new(1920, 1080);
        let frames = 120;
        let start = std::time::Instant::now();
        for f in 0..frames {
            sim.step(1.0 / 60.0, V2::new(-1000.0, -1000.0));
            renderer.render(&sim, &mut buf, &mut mask, Ambient::default(), f as f32 * 0.016);
        }
        let ms = start.elapsed().as_secs_f64() * 1000.0 / frames as f64;
        println!("1080p Heavy step+render: {ms:.2} ms/frame ({} sprites)", sim.sprite_count());
    }
}
