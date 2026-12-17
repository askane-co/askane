use std::collections::HashMap;

use crate::budget::BudgetCore;

pub const MAX_TTF_FILE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_TTF_TABLES: usize = 64;
pub const MAX_TTF_GLYPHS: usize = 65_536;
pub const MAX_GLYPH_CONTOURS: usize = 512;
pub const MAX_GLYPH_POINTS: usize = 8_192;
pub const MAX_COMPOUND_DEPTH: usize = 8;
pub const MAX_KERN_PAIRS: usize = 32_768;
pub const MAX_TTF_GLYPH_DIM: i32 = 512;

#[inline]
fn be_u16(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off.checked_add(2)?)?;
    Some(u16::from_be_bytes([s[0], s[1]]))
}

#[inline]
fn be_i16(b: &[u8], off: usize) -> Option<i16> {
    be_u16(b, off).map(|v| v as i16)
}

#[inline]
fn be_u32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

#[derive(Clone, Copy, Debug)]
struct TableSpan {
    offset: usize,
    len: usize,
}

#[derive(Clone, Copy, Debug)]
struct GlyphPoint {
    x: f32,
    y: f32,
    on_curve: bool,
}

#[derive(Clone, Debug, Default)]
struct GlyphOutline {
    contours: Vec<Vec<GlyphPoint>>,
}

#[derive(Clone, Debug)]
pub struct TtfFont {
    data: Vec<u8>,
    pub units_per_em: u16,
    pub ascender: i16,
    pub descender: i16,
    pub line_gap: i16,
    pub num_glyphs: u16,
    pub num_hmetrics: u16,
    pub index_to_loc_format: i16,
    hmtx: TableSpan,
    loca: TableSpan,
    glyf: TableSpan,
    cmap_subtable: usize,
    cmap_format: u16,
    pub kern_pairs: HashMap<(u16, u16), i16>,
    pub charged_bytes: u64,
}

impl TtfFont {
    pub fn refund_to(&mut self, budget: Option<&BudgetCore>) {
        let bytes = std::mem::take(&mut self.charged_bytes);
        if bytes > 0 {
            if let Some(b) = budget {
                b.refund_alloc(bytes);
            }
        }
    }

    pub fn line_height_px(&self, size: i32) -> i32 {
        let raw = (self.ascender as i32 - self.descender as i32 + self.line_gap as i32).max(1);
        let scaled = ((raw as f64) * (size as f64)) / (self.units_per_em.max(1) as f64);
        scaled.round().max(1.0) as i32
    }

    pub fn lookup_glyph_id(&self, cp: u32) -> u16 {
        let b = &self.data;
        let off = self.cmap_subtable;
        if self.cmap_format == 4 {
            let Some(cp16) = u16::try_from(cp).ok() else {
                return 0;
            };
            let Some(seg_count_x2) = be_u16(b, off + 6) else {
                return 0;
            };
            let seg_count = (seg_count_x2 / 2) as usize;
            if seg_count == 0 || seg_count > 16_384 {
                return 0;
            }
            let end_base = off + 14;
            let start_base = end_base + seg_count * 2 + 2;
            let delta_base = start_base + seg_count * 2;
            let range_base = delta_base + seg_count * 2;
            for i in 0..seg_count {
                let Some(end_c) = be_u16(b, end_base + i * 2) else {
                    return 0;
                };
                if cp16 > end_c {
                    continue;
                }
                let Some(start_c) = be_u16(b, start_base + i * 2) else {
                    return 0;
                };
                if cp16 < start_c {
                    return 0;
                }
                let delta = be_i16(b, delta_base + i * 2).unwrap_or(0);
                let range_off = be_u16(b, range_base + i * 2).unwrap_or(0);
                if range_off == 0 {
                    return (cp16 as i32).wrapping_add(delta as i32) as u16;
                }
                let glyph_idx_off = range_base + i * 2 + (range_off as usize) + ((cp16 - start_c) as usize) * 2;
                let gid = be_u16(b, glyph_idx_off).unwrap_or(0);
                if gid == 0 {
                    return 0;
                }
                return (gid as i32).wrapping_add(delta as i32) as u16;
            }
            0
        } else if self.cmap_format == 12 {
            let Some(n_groups) = be_u32(b, off + 12) else {
                return 0;
            };
            let n = (n_groups as usize).min(65_536);
            let mut lo = 0usize;
            let mut hi = n;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let g_off = off + 16 + mid * 12;
                let (Some(start_c), Some(end_c), Some(start_g)) =
                    (be_u32(b, g_off), be_u32(b, g_off + 4), be_u32(b, g_off + 8))
                else {
                    return 0;
                };
                if cp < start_c {
                    hi = mid;
                } else if cp > end_c {
                    lo = mid + 1;
                } else {
                    let gid = start_g.wrapping_add(cp - start_c);
                    return if gid < (self.num_glyphs as u32) {
                        gid as u16
                    } else {
                        0
                    };
                }
            }
            0
        } else {
            0
        }
    }

    pub fn advance_and_lsb(&self, gid: u16) -> (u16, i16) {
        let b = &self.data;
        let n_hm = self.num_hmetrics as usize;
        if n_hm == 0 {
            return (self.units_per_em / 2, 0);
        }
        let gi = gid as usize;
        if gi < n_hm {
            let off = self.hmtx.offset + gi * 4;
            let adv = be_u16(b, off).unwrap_or(0);
            let lsb = be_i16(b, off + 2).unwrap_or(0);
            (adv, lsb)
        } else {
            let adv = be_u16(b, self.hmtx.offset + (n_hm - 1) * 4).unwrap_or(0);
            let extra_idx = gi - n_hm;
            let lsb = be_i16(b, self.hmtx.offset + n_hm * 4 + extra_idx * 2).unwrap_or(0);
            (adv, lsb)
        }
    }

    pub fn kerning_px(&self, prev_cp: Option<u32>, cp: u32, size: i32) -> i32 {
        let Some(pcp) = prev_cp else {
            return 0;
        };
        if self.kern_pairs.is_empty() {
            return 0;
        }
        let g0 = self.lookup_glyph_id(pcp);
        let g1 = self.lookup_glyph_id(cp);
        if g0 == 0 || g1 == 0 {
            return 0;
        }
        let raw = self.kern_pairs.get(&(g0, g1)).copied().unwrap_or(0);
        if raw == 0 {
            return 0;
        }
        let scale = (size as f64) / (self.units_per_em.max(1) as f64);
        ((raw as f64) * scale).round() as i32
    }

    pub fn advance_px(&self, cp: u32, size: i32) -> i32 {
        let gid = self.lookup_glyph_id(cp);
        let (adv, _) = self.advance_and_lsb(gid);
        let scale = (size as f64) / (self.units_per_em.max(1) as f64);
        ((adv as f64) * scale).round().max(1.0) as i32
    }

    fn glyph_byte_range(&self, gid: u16) -> Option<(usize, usize)> {
        if gid >= self.num_glyphs {
            return None;
        }
        let b = &self.data;
        let idx = gid as usize;
        let (s0, s1) = if self.index_to_loc_format == 0 {
            let o0 = be_u16(b, self.loca.offset + idx * 2)? as usize * 2;
            let o1 = be_u16(b, self.loca.offset + (idx + 1) * 2)? as usize * 2;
            (o0, o1)
        } else {
            let o0 = be_u32(b, self.loca.offset + idx * 4)? as usize;
            let o1 = be_u32(b, self.loca.offset + (idx + 1) * 4)? as usize;
            (o0, o1)
        };
        if s1 <= s0 || s1 > self.glyf.len {
            return None;
        }
        let g_start = self.glyf.offset.checked_add(s0)?;
        let g_end = self.glyf.offset.checked_add(s1)?;
        if g_end > self.data.len() {
            return None;
        }
        Some((g_start, g_end))
    }

    fn decode_outline(&self, gid: u16, depth: usize) -> Result<GlyphOutline, String> {
        if depth > MAX_COMPOUND_DEPTH {
            return Err("TTF compound glyph recursion depth exceeded".to_string());
        }
        let Some((g_start, g_end)) = self.glyph_byte_range(gid) else {
            return Ok(GlyphOutline::default());
        };
        let slice = &self.data[g_start..g_end];
        if slice.len() < 10 {
            return Err("TTF glyph header truncated".to_string());
        }
        let num_contours = be_i16(slice, 0).unwrap_or(0);
        if num_contours == 0 {
            return Ok(GlyphOutline::default());
        }
        if num_contours > 0 {
            let n_cont = num_contours as usize;
            if n_cont > MAX_GLYPH_CONTOURS {
                return Err("TTF glyph contour count exceeds limit".to_string());
            }
            let end_pts_off = 10usize;
            let instr_len_off = end_pts_off + n_cont * 2;
            let instr_len = be_u16(slice, instr_len_off).ok_or_else(|| "TTF glyph truncated".to_string())? as usize;
            // Hinting bytecode is explicitly disabled: skip instruction bytes cleanly without parsing/executing.
            let flags_start = instr_len_off
                .checked_add(2)
                .and_then(|v| v.checked_add(instr_len))
                .ok_or_else(|| "TTF glyph offset overflow".to_string())?;
            if flags_start > slice.len() {
                return Err("TTF glyph instruction block exceeds glyph bounds".to_string());
            }

            let mut end_pts = Vec::with_capacity(n_cont);
            let mut prev_end = -1i32;
            for i in 0..n_cont {
                let ep = be_u16(slice, end_pts_off + i * 2).ok_or_else(|| "TTF endPts truncated".to_string())? as i32;
                if ep <= prev_end {
                    return Err("TTF glyph endPtsOfContours not strictly increasing".to_string());
                }
                prev_end = ep;
                end_pts.push(ep as usize);
            }
            let total_pts = prev_end as usize + 1;
            if total_pts > MAX_GLYPH_POINTS {
                return Err("TTF glyph point count exceeds limit".to_string());
            }

            let mut cur = flags_start;
            let mut flags = Vec::with_capacity(total_pts);
            while flags.len() < total_pts {
                let f = *slice.get(cur).ok_or_else(|| "TTF glyph flags truncated".to_string())?;
                cur += 1;
                flags.push(f);
                if (f & 0x08) != 0 {
                    let rep = *slice.get(cur).ok_or_else(|| "TTF glyph repeat count truncated".to_string())? as usize;
                    cur += 1;
                    let rem = total_pts - flags.len();
                    if rep > rem {
                        return Err("TTF glyph repeat count exceeds remaining points".to_string());
                    }
                    for _ in 0..rep {
                        flags.push(f);
                    }
                }
            }

            let mut xs = Vec::with_capacity(total_pts);
            let mut x_acc = 0i32;
            for &f in &flags {
                let x_short = (f & 0x02) != 0;
                let x_same_or_pos = (f & 0x10) != 0;
                let dx = if x_short {
                    let v = *slice.get(cur).ok_or_else(|| "TTF glyph xCoord truncated".to_string())? as i32;
                    cur += 1;
                    if x_same_or_pos { v } else { -v }
                } else if x_same_or_pos {
                    0
                } else {
                    let v = be_i16(slice, cur).ok_or_else(|| "TTF glyph xCoord16 truncated".to_string())? as i32;
                    cur += 2;
                    v
                };
                x_acc = x_acc.saturating_add(dx);
                xs.push(x_acc as f32);
            }

            let mut ys = Vec::with_capacity(total_pts);
            let mut y_acc = 0i32;
            for &f in &flags {
                let y_short = (f & 0x04) != 0;
                let y_same_or_pos = (f & 0x20) != 0;
                let dy = if y_short {
                    let v = *slice.get(cur).ok_or_else(|| "TTF glyph yCoord truncated".to_string())? as i32;
                    cur += 1;
                    if y_same_or_pos { v } else { -v }
                } else if y_same_or_pos {
                    0
                } else {
                    let v = be_i16(slice, cur).ok_or_else(|| "TTF glyph yCoord16 truncated".to_string())? as i32;
                    cur += 2;
                    v
                };
                y_acc = y_acc.saturating_add(dy);
                ys.push(y_acc as f32);
            }

            let mut contours = Vec::with_capacity(n_cont);
            let mut start = 0usize;
            for ep in end_pts {
                let mut pts = Vec::with_capacity(ep + 1 - start);
                for idx in start..=ep {
                    pts.push(GlyphPoint {
                        x: xs[idx],
                        y: ys[idx],
                        on_curve: (flags[idx] & 0x01) != 0,
                    });
                }
                contours.push(pts);
                start = ep + 1;
            }
            return Ok(GlyphOutline { contours });
        }

        // Compound glyph (numberOfContours < 0)
        let mut cur = 10usize;
        let mut out = GlyphOutline::default();
        loop {
            let cflags = be_u16(slice, cur).ok_or_else(|| "TTF compound flags truncated".to_string())?;
            let sub_gid = be_u16(slice, cur + 2).ok_or_else(|| "TTF compound gid truncated".to_string())?;
            cur += 4;
            let words = (cflags & 0x0001) != 0;
            let xy_vals = (cflags & 0x0002) != 0;
            let (arg1, arg2) = if words {
                let a = be_i16(slice, cur).ok_or_else(|| "TTF compound arg1 truncated".to_string())? as f32;
                let b = be_i16(slice, cur + 2).ok_or_else(|| "TTF compound arg2 truncated".to_string())? as f32;
                cur += 4;
                (a, b)
            } else {
                let a = *slice.get(cur).ok_or_else(|| "TTF compound arg1 byte truncated".to_string())? as i8 as f32;
                let b = *slice.get(cur + 1).ok_or_else(|| "TTF compound arg2 byte truncated".to_string())? as i8 as f32;
                cur += 2;
                (a, b)
            };
            let (dx, dy) = if xy_vals { (arg1, arg2) } else { (0.0, 0.0) };
            let (mut a, mut b, mut c, mut d) = (1.0f32, 0.0f32, 0.0f32, 1.0f32);
            if (cflags & 0x0008) != 0 {
                let s = be_i16(slice, cur).ok_or_else(|| "TTF compound scale truncated".to_string())? as f32 / 16384.0;
                cur += 2;
                a = s;
                d = s;
            } else if (cflags & 0x0040) != 0 {
                a = be_i16(slice, cur).ok_or_else(|| "TTF compound xscale truncated".to_string())? as f32 / 16384.0;
                d = be_i16(slice, cur + 2).ok_or_else(|| "TTF compound yscale truncated".to_string())? as f32 / 16384.0;
                cur += 4;
            } else if (cflags & 0x0080) != 0 {
                a = be_i16(slice, cur).ok_or_else(|| "TTF compound 2x2 truncated".to_string())? as f32 / 16384.0;
                b = be_i16(slice, cur + 2).ok_or_else(|| "TTF compound 2x2 truncated".to_string())? as f32 / 16384.0;
                c = be_i16(slice, cur + 4).ok_or_else(|| "TTF compound 2x2 truncated".to_string())? as f32 / 16384.0;
                d = be_i16(slice, cur + 6).ok_or_else(|| "TTF compound 2x2 truncated".to_string())? as f32 / 16384.0;
                cur += 8;
            }
            let sub = self.decode_outline(sub_gid, depth + 1)?;
            for mut cont in sub.contours {
                if out.contours.len() >= MAX_GLYPH_CONTOURS {
                    return Err("TTF compound glyph contour limit exceeded".to_string());
                }
                for pt in &mut cont {
                    let tx = a * pt.x + c * pt.y + dx;
                    let ty = b * pt.x + d * pt.y + dy;
                    pt.x = tx;
                    pt.y = ty;
                }
                out.contours.push(cont);
            }
            if (cflags & 0x0020) == 0 {
                break;
            }
        }
        Ok(out)
    }

    pub fn rasterize_glyph_r8(&self, cp: u32, size: i32) -> Result<(i32, i32, i32, i32, i32, Vec<u8>), String> {
        let gid = self.lookup_glyph_id(cp);
        let (adv_u, _) = self.advance_and_lsb(gid);
        let scale = (size as f32) / (self.units_per_em.max(1) as f32);
        let xadvance = ((adv_u as f32) * scale).round().max(1.0) as i32;
        let baseline_y = ((self.ascender as f32) * scale).round() as i32;

        let outline = self.decode_outline(gid, 0)?;
        if outline.contours.is_empty() {
            return Ok((0, 0, 0, 0, xadvance, Vec::new()));
        }

        // Flatten quadratic Bezier contours to line edges in pixel coordinates (Y down: baseline - y*scale)
        let mut edges: Vec<(f32, f32, f32, f32)> = Vec::new();
        let to_px = |p: GlyphPoint| -> (f32, f32) {
            (p.x * scale, (self.ascender as f32 - p.y) * scale)
        };

        for cont in &outline.contours {
            if cont.len() < 2 {
                continue;
            }
            let n = cont.len();
            // Find starting on-curve point or synthesize midpoint
            let mut seg_pts: Vec<(bool, f32, f32)> = Vec::with_capacity(n + 2);
            for i in 0..n {
                let cur = cont[i];
                let next = cont[(i + 1) % n];
                let (cx, cy) = to_px(cur);
                seg_pts.push((cur.on_curve, cx, cy));
                if !cur.on_curve && !next.on_curve {
                    let (nx, ny) = to_px(next);
                    seg_pts.push((true, 0.5 * (cx + nx), 0.5 * (cy + ny)));
                }
            }
            if seg_pts.is_empty() {
                continue;
            }
            let first_on = seg_pts.iter().position(|p| p.0);
            let ordered: Vec<(bool, f32, f32)> = if let Some(idx) = first_on {
                let mut v = Vec::with_capacity(seg_pts.len());
                v.extend_from_slice(&seg_pts[idx..]);
                v.extend_from_slice(&seg_pts[..idx]);
                v
            } else {
                seg_pts
            };

            let m = ordered.len();
            if m < 2 {
                continue;
            }
            let mut i = 0usize;
            while i < m {
                let (_, x0, y0) = ordered[i];
                let p1 = ordered[(i + 1) % m];
                if p1.0 {
                    if (x1_diff(x0, p1.1, y0, p1.2)) > 1e-4 {
                        edges.push((x0, y0, p1.1, p1.2));
                    }
                    i += 1;
                } else {
                    let p2 = ordered[(i + 2) % m];
                    let (cx, cy) = (p1.1, p1.2);
                    let (x2, y2) = (p2.1, p2.2);
                    let dev = (0.5 * (x0 + x2) - cx).abs() + (0.5 * (y0 + y2) - cy).abs();
                    let steps = (dev * 2.0).ceil().clamp(2.0, 16.0) as usize;
                    let mut px_prev = x0;
                    let mut py_prev = y0;
                    for s in 1..=steps {
                        let t = (s as f32) / (steps as f32);
                        let omt = 1.0 - t;
                        let px = omt * omt * x0 + 2.0 * omt * t * cx + t * t * x2;
                        let py = omt * omt * y0 + 2.0 * omt * t * cy + t * t * y2;
                        if (py - py_prev).abs() > 1e-5 || (px - px_prev).abs() > 1e-5 {
                            edges.push((px_prev, py_prev, px, py));
                        }
                        px_prev = px;
                        py_prev = py;
                    }
                    i += 2;
                }
            }
        }

        if edges.is_empty() {
            return Ok((0, 0, 0, 0, xadvance, Vec::new()));
        }

        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &(x0, y0, x1, y1) in &edges {
            min_x = min_x.min(x0).min(x1);
            min_y = min_y.min(y0).min(y1);
            max_x = max_x.max(x0).max(x1);
            max_y = max_y.max(y0).max(y1);
        }
        if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
            return Ok((0, 0, 0, 0, xadvance, Vec::new()));
        }

        let ix0 = (min_x.floor() as i32) - 1;
        let iy0 = (min_y.floor() as i32) - 1;
        let ix1 = (max_x.ceil() as i32) + 1;
        let iy1 = (max_y.ceil() as i32) + 1;
        let gw = (ix1 - ix0).clamp(0, MAX_TTF_GLYPH_DIM);
        let gh = (iy1 - iy0).clamp(0, MAX_TTF_GLYPH_DIM);
        if gw == 0 || gh == 0 {
            return Ok((0, 0, 0, 0, xadvance, Vec::new()));
        }

        let mut cov = vec![0u8; (gw as usize) * (gh as usize)];
        // 4x4 subpixel super-sampled nonzero winding scanline rasterizer
        let sub_offsets = [0.125f32, 0.375, 0.625, 0.875];
        let mut xs_hit = Vec::with_capacity(64);
        for py in 0..gh {
            let row_off = (py as usize) * (gw as usize);
            let mut row_counts = vec![0u8; gw as usize];
            for &sy in &sub_offsets {
                let y = (iy0 + py) as f32 + sy;
                xs_hit.clear();
                for &(x0, y0, x1, y1) in &edges {
                    if (y0 <= y && y < y1) || (y1 <= y && y < y0) {
                        let t = (y - y0) / (y1 - y0);
                        let x_int = x0 + t * (x1 - x0);
                        let dir: i32 = if y1 > y0 { 1 } else { -1 };
                        xs_hit.push((x_int, dir));
                    }
                }
                xs_hit.sort_by(|a, b| a.0.total_cmp(&b.0));
                if xs_hit.is_empty() {
                    continue;
                }
                for &sx_sub in &sub_offsets {
                    let mut winding = 0i32;
                    let mut ei = 0usize;
                    let base_x = ix0 as f32 + sx_sub;
                    for px in 0..gw {
                        let x = base_x + (px as f32);
                        while ei < xs_hit.len() && xs_hit[ei].0 <= x {
                            winding += xs_hit[ei].1;
                            ei += 1;
                        }
                        if winding != 0 {
                            row_counts[px as usize] += 1;
                        }
                    }
                }
            }
            for px in 0..gw {
                let c = row_counts[px as usize];
                cov[row_off + (px as usize)] = ((c as u16 * 255 + 8) / 16) as u8;
            }
        }
        let _ = baseline_y;
        Ok((gw, gh, ix0, iy0, xadvance, cov))
    }
}

#[inline]
fn x1_diff(x0: f32, x1: f32, y0: f32, y1: f32) -> f32 {
    (x1 - x0).abs() + (y1 - y0).abs()
}

pub fn parse_ttf_bytes(
    raw: &[u8],
    budget: Option<&BudgetCore>,
) -> Result<TtfFont, String> {
    if raw.len() < 12 {
        return Err("TTF font truncated (< 12 bytes)".to_string());
    }
    if raw.len() > MAX_TTF_FILE_BYTES {
        return Err(format!("TTF file exceeds {} byte limit", MAX_TTF_FILE_BYTES));
    }
    let sfnt = be_u32(raw, 0).ok_or_else(|| "TTF header unreadable".to_string())?;
    // Allow standard TrueType sfnt tags (0x00010000 / "true"); reject CFF-only OTTO cleanly.
    if sfnt == 0x4F54_544F {
        return Err("OpenType CFF (.otf) outlines are not supported (use TrueType .ttf outlines)".to_string());
    }
    if sfnt != 0x0001_0000 && sfnt != 0x7472_7565 {
        return Err("Invalid TTF sfnt signature (expected TrueType 0x00010000)".to_string());
    }
    let num_tables = be_u16(raw, 4).ok_or_else(|| "TTF numTables missing".to_string())? as usize;
    if num_tables == 0 || num_tables > MAX_TTF_TABLES {
        return Err(format!("TTF table count {} out of 1..={}", num_tables, MAX_TTF_TABLES));
    }
    let dir_end = 12usize
        .checked_add(num_tables * 16)
        .ok_or_else(|| "TTF directory overflow".to_string())?;
    if dir_end > raw.len() {
        return Err("TTF table directory exceeds file length".to_string());
    }

    let mut tables: HashMap<[u8; 4], TableSpan> = HashMap::new();
    for i in 0..num_tables {
        let rec = 12 + i * 16;
        let tag = [raw[rec], raw[rec + 1], raw[rec + 2], raw[rec + 3]];
        // Explicitly skip hinting bytecode tables (`fpgm`, `prep`, `cvt `)
        if &tag == b"fpgm" || &tag == b"prep" || &tag == b"cvt " {
            continue;
        }
        let offset = be_u32(raw, rec + 8).unwrap_or(0) as usize;
        let len = be_u32(raw, rec + 12).unwrap_or(0) as usize;
        let end = offset
            .checked_add(len)
            .ok_or_else(|| "TTF table offset overflow".to_string())?;
        if end > raw.len() {
            return Err("TTF table span exceeds file length".to_string());
        }
        tables.insert(tag, TableSpan { offset, len });
    }

    let need = |tag: &[u8; 4]| -> Result<TableSpan, String> {
        tables
            .get(tag)
            .copied()
            .ok_or_else(|| format!("TTF missing required '{}' table", std::str::from_utf8(tag).unwrap_or("?")))
    };

    let head = need(b"head")?;
    let hhea = need(b"hhea")?;
    let maxp = need(b"maxp")?;
    let hmtx = need(b"hmtx")?;
    let loca = need(b"loca")?;
    let glyf = need(b"glyf")?;
    let cmap = need(b"cmap")?;

    if head.len < 54 || hhea.len < 36 || maxp.len < 6 || cmap.len < 4 {
        return Err("TTF core table length invalid".to_string());
    }
    let units_per_em = be_u16(raw, head.offset + 18).unwrap_or(0);
    if !(16..=16_384).contains(&units_per_em) {
        return Err(format!("TTF invalid unitsPerEm: {}", units_per_em));
    }
    let index_to_loc_format = be_i16(raw, head.offset + 50).unwrap_or(-1);
    if index_to_loc_format != 0 && index_to_loc_format != 1 {
        return Err("TTF invalid indexToLocFormat".to_string());
    }

    let ascender = be_i16(raw, hhea.offset + 4).unwrap_or(units_per_em as i16);
    let descender = be_i16(raw, hhea.offset + 6).unwrap_or(-(units_per_em as i16) / 4);
    let line_gap = be_i16(raw, hhea.offset + 8).unwrap_or(0);
    let num_hmetrics = be_u16(raw, hhea.offset + 34).unwrap_or(0);
    let num_glyphs = be_u16(raw, maxp.offset + 4).unwrap_or(0);
    if num_glyphs == 0 || (num_glyphs as usize) > MAX_TTF_GLYPHS {
        return Err("TTF invalid glyph count".to_string());
    }
    let min_loca_len = ((num_glyphs as usize) + 1) * if index_to_loc_format == 0 { 2 } else { 4 };
    if loca.len < min_loca_len {
        return Err("TTF loca table truncated".to_string());
    }
    if (num_hmetrics as usize) * 4 > hmtx.len {
        return Err("TTF hmtx table truncated".to_string());
    }

    // Select best Unicode cmap subtable (prefer Format 12 UCS-4, fallback Format 4 BMP)
    let cmap_num = be_u16(raw, cmap.offset + 2).unwrap_or(0) as usize;
    if 4 + cmap_num * 8 > cmap.len {
        return Err("TTF cmap subtable directory truncated".to_string());
    }
    let mut best_fmt = 0u16;
    let mut best_off = 0usize;
    for i in 0..cmap_num {
        let e = cmap.offset + 4 + i * 8;
        let plat = be_u16(raw, e).unwrap_or(0);
        let enc = be_u16(raw, e + 2).unwrap_or(0);
        let sub_rel = be_u32(raw, e + 4).unwrap_or(0) as usize;
        if !(plat == 0 || (plat == 3 && (enc == 1 || enc == 10))) {
            continue;
        }
        let Some(sub_off) = cmap.offset.checked_add(sub_rel) else {
            continue;
        };
        if sub_off + 16 > cmap.offset + cmap.len {
            continue;
        }
        let fmt = be_u16(raw, sub_off).unwrap_or(0);
        if fmt == 12 {
            best_fmt = 12;
            best_off = sub_off;
            break;
        } else if fmt == 4 && best_fmt == 0 {
            best_fmt = 4;
            best_off = sub_off;
        }
    }
    if best_fmt == 0 {
        return Err("TTF lacks supported Unicode cmap (format 4 or 12)".to_string());
    }

    let mut kern_pairs = HashMap::new();
    if let Some(kern) = tables.get(b"kern").copied() {
        if kern.len >= 4 {
            let n_sub = be_u16(raw, kern.offset + 2).unwrap_or(0) as usize;
            let mut kcur = kern.offset + 4;
            for _ in 0..n_sub.min(16) {
                if kcur + 6 > kern.offset + kern.len {
                    break;
                }
                let sub_len = be_u16(raw, kcur + 2).unwrap_or(0) as usize;
                let cov = be_u16(raw, kcur + 4).unwrap_or(0);
                let format = cov >> 8;
                let horiz = (cov & 1) != 0;
                if format == 0 && horiz && kcur + 14 <= kern.offset + kern.len {
                    let npairs = be_u16(raw, kcur + 6).unwrap_or(0) as usize;
                    let pair_end = kcur + 14 + npairs.min(MAX_KERN_PAIRS) * 6;
                    if pair_end <= kern.offset + kern.len {
                        for pi in 0..npairs.min(MAX_KERN_PAIRS) {
                            let po = kcur + 14 + pi * 6;
                            if let (Some(l), Some(r), Some(v)) = (be_u16(raw, po), be_u16(raw, po + 2), be_i16(raw, po + 4)) {
                                if kern_pairs.len() < MAX_KERN_PAIRS {
                                    kern_pairs.insert((l, r), v);
                                }
                            }
                        }
                    }
                }
                if sub_len < 6 {
                    break;
                }
                kcur = kcur.saturating_add(sub_len);
            }
        }
    }

    let charge = raw
        .len()
        .saturating_add(kern_pairs.len() * 8) as u64;
    if let Some(b) = budget {
        b.charge_alloc(charge)?;
    }

    Ok(TtfFont {
        data: raw.to_vec(),
        units_per_em,
        ascender,
        descender,
        line_gap,
        num_glyphs,
        num_hmetrics,
        index_to_loc_format,
        hmtx,
        loca,
        glyf,
        cmap_subtable: best_off,
        cmap_format: best_fmt,
        kern_pairs,
        charged_bytes: if budget.is_some() { charge } else { 0 },
    })
}
