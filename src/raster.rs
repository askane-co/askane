use crate::scene::geom::{Mat4, Vec3, Vec4};
use crate::scene::model::{AlphaMode, Material, MeshData, Model, compute_world_matrix};
use crate::surface::{ClipRect, DepthBuffer, stroke_line_clipped};

#[derive(Clone, Copy, Debug)]
pub struct TextureView<'a> {
    pub width: i32,
    pub height: i32,
    pub pixels: &'a [u32],
    pub bilinear: bool,
}

impl<'a> TextureView<'a> {
    #[inline]
    fn fetch_argb(&self, ix: i32, iy: i32) -> [f32; 4] {
        let x = ix.rem_euclid(self.width) as usize;
        let y = iy.rem_euclid(self.height) as usize;
        let px = self.pixels[y * (self.width as usize) + x];
        [
            ((px >> 16) & 0xFF) as f32 * (1.0 / 255.0),
            ((px >> 8) & 0xFF) as f32 * (1.0 / 255.0),
            (px & 0xFF) as f32 * (1.0 / 255.0),
            ((px >> 24) & 0xFF) as f32 * (1.0 / 255.0),
        ]
    }

    #[inline]
    pub fn sample(&self, u: f32, v: f32) -> [f32; 4] {
        if self.width <= 0 || self.height <= 0 || self.pixels.is_empty() {
            return [1.0, 1.0, 1.0, 1.0];
        }
        let uu = u.rem_euclid(1.0);
        let vv = v.rem_euclid(1.0);
        if !self.bilinear {
            let tx = ((uu * (self.width as f32)) as i32).clamp(0, self.width - 1);
            let ty = ((vv * (self.height as f32)) as i32).clamp(0, self.height - 1);
            return self.fetch_argb(tx, ty);
        }
        let fx = uu * (self.width as f32) - 0.5;
        let fy = vv * (self.height as f32) - 0.5;
        let x0 = fx.floor() as i32;
        let y0 = fy.floor() as i32;
        let tx = fx - (x0 as f32);
        let ty = fy - (y0 as f32);
        let c00 = self.fetch_argb(x0, y0);
        let c10 = self.fetch_argb(x0 + 1, y0);
        let c01 = self.fetch_argb(x0, y0 + 1);
        let c11 = self.fetch_argb(x0 + 1, y0 + 1);
        let mut out = [0.0f32; 4];
        for i in 0..4 {
            let a = c00[i] + (c10[i] - c00[i]) * tx;
            let b = c01[i] + (c11[i] - c01[i]) * tx;
            out[i] = a + (b - a) * ty;
        }
        out
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ClipVertex {
    pub pos: Vec4,
    pub normal: Vec3,
    pub uv: [f32; 2],
    pub color: [f32; 4],
}

impl ClipVertex {
    #[inline]
    pub fn lerp(a: Self, b: Self, t: f32) -> Self {
        let inv = 1.0 - t;
        Self {
            pos: Vec4::new(
                a.pos.x * inv + b.pos.x * t,
                a.pos.y * inv + b.pos.y * t,
                a.pos.z * inv + b.pos.z * t,
                a.pos.w * inv + b.pos.w * t,
            ),
            normal: Vec3::new(
                a.normal.x * inv + b.normal.x * t,
                a.normal.y * inv + b.normal.y * t,
                a.normal.z * inv + b.normal.z * t,
            ),
            uv: [a.uv[0] * inv + b.uv[0] * t, a.uv[1] * inv + b.uv[1] * t],
            color: [
                a.color[0] * inv + b.color[0] * t,
                a.color[1] * inv + b.color[1] * t,
                a.color[2] * inv + b.color[2] * t,
                a.color[3] * inv + b.color[3] * t,
            ],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ScreenVertex {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub inv_w: f32,
    pub normal: Vec3,
    pub uv: [f32; 2],
    pub color: [f32; 4],
}

#[derive(Clone, Copy, Debug)]
pub struct RasterOptions<'a> {
    pub model_mat: Mat4,
    pub mvp: Mat4,
    pub base_color: [f32; 4],
    pub light_dir: Vec3,
    pub ambient: f32,
    pub lit: bool,
    pub cull_back: bool,
    pub depth_test: bool,
    pub alpha_blend: bool,
    pub alpha_cutoff: Option<f32>,
    pub wireframe: bool,
    pub wireframe_color: u32,
    pub solid_fill: bool,
    pub preserve_dst_alpha: bool,
    pub texture: Option<TextureView<'a>>,
}

impl<'a> Default for RasterOptions<'a> {
    fn default() -> Self {
        Self {
            model_mat: Mat4::identity(),
            mvp: Mat4::identity(),
            base_color: [1.0, 1.0, 1.0, 1.0],
            light_dir: Vec3::new(0.4, 0.8, 0.5).normalize(),
            ambient: 0.25,
            lit: true,
            cull_back: true,
            depth_test: true,
            alpha_blend: false,
            alpha_cutoff: None,
            wireframe: false,
            wireframe_color: 0xFFFF_FFFF,
            solid_fill: true,
            preserve_dst_alpha: false,
            texture: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RasterStats {
    pub triangles_in: u64,
    pub triangles_clipped: u64,
    pub triangles_culled: u64,
    pub pixels_drawn: u64,
    pub pixels_occluded: u64,
}

#[inline]
fn clip_dist(plane: usize, v: &ClipVertex) -> f32 {
    match plane {
        0 => v.pos.z,                      // near: z >= 0 (ZO NDC)
        1 => v.pos.w - v.pos.z,            // far:  z <= w
        2 => v.pos.x + v.pos.w,            // left: -w <= x
        3 => v.pos.w - v.pos.x,            // right: x <= w
        4 => v.pos.y + v.pos.w,            // bottom: -w <= y
        5 => v.pos.w - v.pos.y,            // top: y <= w
        _ => v.pos.w - 1e-6,               // w > 0 guard
    }
}

/// Sutherland-Hodgman clipping against all 6 `[0, 1]` NDC RH frustum planes on stack storage.
pub fn clip_triangle_homogenous(tri: [ClipVertex; 3], out: &mut [ClipVertex; 12]) -> usize {
    let mut work_a = [tri[0]; 12];
    let mut len_a = 3usize;
    work_a[0] = tri[0];
    work_a[1] = tri[1];
    work_a[2] = tri[2];

    let mut work_b = [tri[0]; 12];
    for plane in 0..=6usize {
        if len_a < 3 {
            return 0;
        }
        let mut len_b = 0usize;
        let mut prev = work_a[len_a - 1];
        let mut prev_d = clip_dist(plane, &prev);
        for cur in work_a.iter().take(len_a).copied() {
            let cur_d = clip_dist(plane, &cur);
            let cur_in = cur_d >= 0.0;
            let prev_in = prev_d >= 0.0;
            if cur_in != prev_in {
                let denom = prev_d - cur_d;
                if denom.abs() > 1e-12 && len_b < work_b.len() {
                    let t = (prev_d / denom).clamp(0.0, 1.0);
                    work_b[len_b] = ClipVertex::lerp(prev, cur, t);
                    len_b += 1;
                }
            }
            if cur_in && len_b < work_b.len() {
                work_b[len_b] = cur;
                len_b += 1;
            }
            prev = cur;
            prev_d = cur_d;
        }
        work_a[..len_b].copy_from_slice(&work_b[..len_b]);
        len_a = len_b;
    }
    out[..len_a].copy_from_slice(&work_a[..len_a]);
    len_a
}

#[inline]
fn edge_ccw_area(ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32) -> f32 {
    (bx - ax) * (py - ay) - (by - ay) * (px - ax)
}

#[inline]
fn is_top_left_neg(ax: f32, ay: f32, bx: f32, by: f32) -> bool {
    (ay == by && bx < ax) || by > ay
}

#[inline]
fn pack_argb(r: f32, g: f32, b: f32, a: f32, preserve_dst_alpha: bool) -> u32 {
    let ri = (r * 255.0).round().clamp(0.0, 255.0) as u32;
    let gi = (g * 255.0).round().clamp(0.0, 255.0) as u32;
    let bi = (b * 255.0).round().clamp(0.0, 255.0) as u32;
    let ai = if preserve_dst_alpha {
        0
    } else {
        (a * 255.0).round().clamp(0.0, 255.0) as u32
    };
    (ai << 24) | (ri << 16) | (gi << 8) | bi
}

#[inline]
fn blend_argb(dst: u32, r: f32, g: f32, b: f32, a: f32, preserve_dst_alpha: bool) -> u32 {
    let sr = (r * 255.0).round().clamp(0.0, 255.0);
    let sg = (g * 255.0).round().clamp(0.0, 255.0);
    let sb = (b * 255.0).round().clamp(0.0, 255.0);
    let sa = a.clamp(0.0, 1.0);
    let inv = 1.0 - sa;
    let dr = ((dst >> 16) & 0xFF) as f32;
    let dg = ((dst >> 8) & 0xFF) as f32;
    let db = (dst & 0xFF) as f32;
    let or = (sr * sa + dr * inv).round().clamp(0.0, 255.0) as u32;
    let og = (sg * sa + dg * inv).round().clamp(0.0, 255.0) as u32;
    let ob = (sb * sa + db * inv).round().clamp(0.0, 255.0) as u32;
    let oa = if preserve_dst_alpha {
        dst & 0xFF00_0000
    } else {
        let da = ((dst >> 24) & 0xFF) as f32;
        ((sa * 255.0 + da * inv).round().clamp(0.0, 255.0) as u32) << 24
    };
    oa | (or << 16) | (og << 8) | ob
}

#[allow(clippy::too_many_arguments)]
pub fn rasterize_screen_triangle(
    v0: ScreenVertex,
    mut v1: ScreenVertex,
    mut v2: ScreenVertex,
    buf: &mut [u32],
    mut depth: Option<&mut DepthBuffer>,
    bw: i32,
    bh: i32,
    clip: ClipRect,
    opts: &RasterOptions<'_>,
    perspective_correct: bool,
    stats: &mut RasterStats,
    mut tick_pixels: impl FnMut(usize) -> Result<(), String>,
) -> Result<(), String> {
    if bw <= 0 || bh <= 0 {
        return Ok(());
    }
    let eff = ClipRect::full(bw, bh).intersect(clip);
    if eff.x0 >= eff.x1 || eff.y0 >= eff.y1 {
        return Ok(());
    }

    let mut area2 = edge_ccw_area(v0.x, v0.y, v1.x, v1.y, v2.x, v2.y);
    if !area2.is_finite() || area2.abs() < 1e-4 {
        return Ok(());
    }
    if opts.cull_back && area2 >= 0.0 {
        stats.triangles_culled += 1;
        return Ok(());
    }
    if area2 > 0.0 {
        std::mem::swap(&mut v1, &mut v2);
        area2 = -area2;
    }

    if opts.solid_fill {
        let min_x = (v0.x.min(v1.x).min(v2.x).floor() as i32).max(eff.x0);
        let min_y = (v0.y.min(v1.y).min(v2.y).floor() as i32).max(eff.y0);
        let max_x = (v0.x.max(v1.x).max(v2.x).ceil() as i32).min(eff.x1 - 1);
        let max_y = (v0.y.max(v1.y).max(v2.y).ceil() as i32).min(eff.y1 - 1);

        if min_x <= max_x && min_y <= max_y {
            let inv_area = 1.0 / (-area2);
            let bias0 = if is_top_left_neg(v1.x, v1.y, v2.x, v2.y) { 0.0 } else { -1e-5 };
            let bias1 = if is_top_left_neg(v2.x, v2.y, v0.x, v0.y) { 0.0 } else { -1e-5 };
            let bias2 = if is_top_left_neg(v0.x, v0.y, v1.x, v1.y) { 0.0 } else { -1e-5 };

            // Pre-compute screen-linear or perspective-weighted attributes
            let (w0, w1, w2) = if perspective_correct {
                (v0.inv_w, v1.inv_w, v2.inv_w)
            } else {
                (1.0, 1.0, 1.0)
            };

            let u0w = v0.uv[0] * w0;
            let v0w = v0.uv[1] * w0;
            let u1w = v1.uv[0] * w1;
            let v1w = v1.uv[1] * w1;
            let u2w = v2.uv[0] * w2;
            let v2w = v2.uv[1] * w2;

            let l0 = if opts.lit {
                (opts.ambient + (1.0 - opts.ambient) * v0.normal.dot(opts.light_dir).max(0.0))
                    .clamp(0.0, 1.5)
            } else {
                1.0
            };
            let l1 = if opts.lit {
                (opts.ambient + (1.0 - opts.ambient) * v1.normal.dot(opts.light_dir).max(0.0))
                    .clamp(0.0, 1.5)
            } else {
                1.0
            };
            let l2 = if opts.lit {
                (opts.ambient + (1.0 - opts.ambient) * v2.normal.dot(opts.light_dir).max(0.0))
                    .clamp(0.0, 1.5)
            } else {
                1.0
            };

            let c0w = [
                v0.color[0] * opts.base_color[0] * l0 * w0,
                v0.color[1] * opts.base_color[1] * l0 * w0,
                v0.color[2] * opts.base_color[2] * l0 * w0,
                v0.color[3] * opts.base_color[3] * w0,
            ];
            let c1w = [
                v1.color[0] * opts.base_color[0] * l1 * w1,
                v1.color[1] * opts.base_color[1] * l1 * w1,
                v1.color[2] * opts.base_color[2] * l1 * w1,
                v1.color[3] * opts.base_color[3] * w1,
            ];
            let c2w = [
                v2.color[0] * opts.base_color[0] * l2 * w2,
                v2.color[1] * opts.base_color[1] * l2 * w2,
                v2.color[2] * opts.base_color[2] * l2 * w2,
                v2.color[3] * opts.base_color[3] * w2,
            ];

            // Negated edge steps (positive interior)
            let de0_dx = v2.y - v1.y;
            let de0_dy = v1.x - v2.x;
            let de1_dx = v0.y - v2.y;
            let de1_dy = v2.x - v0.x;
            let de2_dx = v1.y - v0.y;
            let de2_dy = v0.x - v1.x;

            let start_x = min_x as f32 + 0.5;
            let start_y = min_y as f32 + 0.5;
            let mut row_e0 = -edge_ccw_area(v1.x, v1.y, v2.x, v2.y, start_x, start_y);
            let mut row_e1 = -edge_ccw_area(v2.x, v2.y, v0.x, v0.y, start_x, start_y);
            let mut row_e2 = -edge_ccw_area(v0.x, v0.y, v1.x, v1.y, start_x, start_y);

            let bw_u = bw as usize;
            let mut batch_pixels = 0usize;

            for py in min_y..=max_y {
                let row = (py as usize) * bw_u;
                let mut e0 = row_e0;
                let mut e1 = row_e1;
                let mut e2 = row_e2;

                for px in min_x..=max_x {
                    if e0 + bias0 >= 0.0 && e1 + bias1 >= 0.0 && e2 + bias2 >= 0.0 {
                        batch_pixels += 1;
                        if (batch_pixels & 4095) == 0 {
                            tick_pixels(4096)?;
                        }
                        let b0 = (e0 * inv_area).max(0.0);
                        let b1 = (e1 * inv_area).max(0.0);
                        let b2 = (e2 * inv_area).max(0.0);

                        let denom = b0 * w0 + b1 * w1 + b2 * w2;
                        let rec = if denom > 1e-12 { 1.0 / denom } else { 1.0 };

                        let mut fr = (b0 * c0w[0] + b1 * c1w[0] + b2 * c2w[0]) * rec;
                        let mut fg = (b0 * c0w[1] + b1 * c1w[1] + b2 * c2w[1]) * rec;
                        let mut fb = (b0 * c0w[2] + b1 * c1w[2] + b2 * c2w[2]) * rec;
                        let mut fa = (b0 * c0w[3] + b1 * c1w[3] + b2 * c2w[3]) * rec;

                        if let Some(tex) = opts.texture {
                            let u = (b0 * u0w + b1 * u1w + b2 * u2w) * rec;
                            let v = (b0 * v0w + b1 * v1w + b2 * v2w) * rec;
                            let ts = tex.sample(u, v);
                            fr *= ts[0];
                            fg *= ts[1];
                            fb *= ts[2];
                            fa *= ts[3];
                        }

                        if let Some(cutoff) = opts.alpha_cutoff {
                            if fa < cutoff {
                                e0 += de0_dx;
                                e1 += de1_dx;
                                e2 += de2_dx;
                                continue;
                            }
                        }

                        if opts.depth_test {
                            if let Some(db) = depth.as_deref_mut() {
                                let frag_z = (b0 * v0.z + b1 * v1.z + b2 * v2.z).clamp(0.0, 1.0);
                                if !db.test_and_set(px, py, frag_z) {
                                    stats.pixels_occluded += 1;
                                    e0 += de0_dx;
                                    e1 += de1_dx;
                                    e2 += de2_dx;
                                    continue;
                                }
                            }
                        }

                        let idx = row + (px as usize);
                        if opts.alpha_blend && fa < 0.999 {
                            buf[idx] = blend_argb(buf[idx], fr, fg, fb, fa, opts.preserve_dst_alpha);
                        } else {
                            buf[idx] = pack_argb(fr, fg, fb, fa, opts.preserve_dst_alpha);
                        }
                        stats.pixels_drawn += 1;
                    }
                    e0 += de0_dx;
                    e1 += de1_dx;
                    e2 += de2_dx;
                }
                row_e0 += de0_dy;
                row_e1 += de1_dy;
                row_e2 += de2_dy;
            }
            if (batch_pixels & 4095) != 0 {
                tick_pixels(batch_pixels & 4095)?;
            }
        }
    }

    if opts.wireframe {
        let x0 = v0.x.round() as i32;
        let y0 = v0.y.round() as i32;
        let x1 = v1.x.round() as i32;
        let y1 = v1.y.round() as i32;
        let x2 = v2.x.round() as i32;
        let y2 = v2.y.round() as i32;
        stroke_line_clipped(buf, bw, eff, x0, y0, x1, y1, opts.wireframe_color);
        stroke_line_clipped(buf, bw, eff, x1, y1, x2, y2, opts.wireframe_color);
        stroke_line_clipped(buf, bw, eff, x2, y2, x0, y0, opts.wireframe_color);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn rasterize_clip_triangle(
    tri: [ClipVertex; 3],
    buf: &mut [u32],
    mut depth: Option<&mut DepthBuffer>,
    bw: i32,
    bh: i32,
    clip: ClipRect,
    opts: &RasterOptions<'_>,
    stats: &mut RasterStats,
    mut tick_pixels: impl FnMut(usize) -> Result<(), String>,
) -> Result<(), String> {
    stats.triangles_in += 1;
    let mut clipped = [tri[0]; 12];
    let n = clip_triangle_homogenous(tri, &mut clipped);
    if n < 3 {
        stats.triangles_culled += 1;
        return Ok(());
    }
    stats.triangles_clipped += (n as u64).saturating_sub(2);

    let wf = bw as f32;
    let hf = bh as f32;
    let to_screen = |cv: &ClipVertex| -> Option<ScreenVertex> {
        if cv.pos.w.abs() <= 1e-6 || !cv.pos.w.is_finite() {
            return None;
        }
        let inv_w = 1.0 / cv.pos.w;
        let ndc_x = cv.pos.x * inv_w;
        let ndc_y = cv.pos.y * inv_w;
        let ndc_z = cv.pos.z * inv_w;
        if !ndc_x.is_finite() || !ndc_y.is_finite() || !ndc_z.is_finite() {
            return None;
        }
        Some(ScreenVertex {
            x: (ndc_x * 0.5 + 0.5) * wf,
            y: (0.5 - ndc_y * 0.5) * hf,
            z: ndc_z.clamp(0.0, 1.0),
            inv_w,
            normal: cv.normal,
            uv: cv.uv,
            color: cv.color,
        })
    };

    let Some(sv0) = to_screen(&clipped[0]) else {
        return Ok(());
    };
    for k in 1..(n - 1) {
        let Some(sv1) = to_screen(&clipped[k]) else {
            continue;
        };
        let Some(sv2) = to_screen(&clipped[k + 1]) else {
            continue;
        };
        rasterize_screen_triangle(
            sv0,
            sv1,
            sv2,
            buf,
            depth.as_deref_mut(),
            bw,
            bh,
            clip,
            opts,
            true,
            stats,
            &mut tick_pixels,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn rasterize_mesh_data(
    mesh: &MeshData,
    materials: &[Material],
    buf: &mut [u32],
    mut depth: Option<&mut DepthBuffer>,
    bw: i32,
    bh: i32,
    clip: ClipRect,
    base_opts: &RasterOptions<'_>,
    stats: &mut RasterStats,
    mut tick_pixels: impl FnMut(usize) -> Result<(), String>,
) -> Result<(), String> {
    if mesh.indices.is_empty() || mesh.positions.is_empty() {
        return Ok(());
    }
    let groups_iter: Vec<(usize, usize, Option<&Material>)> = if mesh.groups.is_empty() {
        vec![(0, (mesh.indices.len() / 3) * 3, None)]
    } else {
        mesh.groups
            .iter()
            .map(|g| {
                let mat = g
                    .material_index
                    .and_then(|mi| materials.get(mi as usize));
                (g.first_index as usize, g.index_count as usize, mat)
            })
            .collect()
    };

    for (first, count, mat_opt) in groups_iter {
        let end = first.saturating_add(count).min(mesh.indices.len());
        let mut opts = *base_opts;
        if let Some(mat) = mat_opt {
            opts.base_color = [
                base_opts.base_color[0] * mat.base_color.x,
                base_opts.base_color[1] * mat.base_color.y,
                base_opts.base_color[2] * mat.base_color.z,
                base_opts.base_color[3],
            ];
            if mat.double_sided {
                opts.cull_back = false;
            }
            if mat.unlit {
                opts.lit = false;
            }
            match mat.alpha_mode {
                AlphaMode::Blend => opts.alpha_blend = true,
                AlphaMode::Mask => opts.alpha_cutoff = Some(mat.alpha_cutoff),
                AlphaMode::Opaque => {}
            }
        }

        let mut i = first;
        while i + 2 < end {
            let i0 = mesh.indices[i] as usize;
            let i1 = mesh.indices[i + 1] as usize;
            let i2 = mesh.indices[i + 2] as usize;
            i += 3;
            if i0 >= mesh.positions.len()
                || i1 >= mesh.positions.len()
                || i2 >= mesh.positions.len()
            {
                continue;
            }
            let make_cv = |idx: usize| -> ClipVertex {
                let p = mesh.positions[idx];
                let n = mesh.normals.get(idx).copied().unwrap_or([0.0, 1.0, 0.0]);
                let uv = mesh.uvs.get(idx).copied().unwrap_or([0.0, 0.0]);
                let col = mesh
                    .colors
                    .as_ref()
                    .and_then(|c| c.get(idx).copied())
                    .unwrap_or([1.0, 1.0, 1.0, 1.0]);
                let world_n = opts
                    .model_mat
                    .transform_vector3(Vec3::from_array(n))
                    .normalize();
                ClipVertex {
                    pos: opts.mvp.mul_vec4(Vec4::new(p[0], p[1], p[2], 1.0)),
                    normal: world_n,
                    uv,
                    color: col,
                }
            };
            rasterize_clip_triangle(
                [make_cv(i0), make_cv(i1), make_cv(i2)],
                buf,
                depth.as_deref_mut(),
                bw,
                bh,
                clip,
                &opts,
                stats,
                &mut tick_pixels,
            )?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn rasterize_model(
    model: &Model,
    vp: Mat4,
    extra_model: Mat4,
    buf: &mut [u32],
    mut depth: Option<&mut DepthBuffer>,
    bw: i32,
    bh: i32,
    clip: ClipRect,
    base_opts: &RasterOptions<'_>,
    stats: &mut RasterStats,
    mut tick_pixels: impl FnMut(usize) -> Result<(), String>,
) -> Result<(), String> {
    for node in &model.nodes {
        let Some(mi) = node.mesh else {
            continue;
        };
        let Some(mesh) = model.meshes.get(mi as usize) else {
            continue;
        };
        let node_model = extra_model.mul_mat4(&compute_world_matrix(&model.nodes, node));
        let mut node_opts = *base_opts;
        node_opts.model_mat = node_model;
        node_opts.mvp = vp.mul_mat4(&node_model);
        rasterize_mesh_data(
            mesh,
            &model.materials,
            buf,
            depth.as_deref_mut(),
            bw,
            bh,
            clip,
            &node_opts,
            stats,
            &mut tick_pixels,
        )?;
    }
    Ok(())
}
