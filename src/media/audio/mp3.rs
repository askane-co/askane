use std::sync::OnceLock;

use crate::media::{check_deadline, err_corrupt, err_limit, err_unsupported};
use crate::media::audio::flac::MsbBits;

const MAX_MP3_FRAMES: usize = 500_000;

const BITRATES_V1_L3: [u32; 16] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
];
const BITRATES_V2_L3: [u32; 16] = [
    0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
];
const SAMPLE_RATES_V1: [u32; 4] = [44_100, 48_000, 32_000, 0];

const SFB_L_44100: [usize; 22] = [
    0, 4, 8, 12, 16, 20, 24, 30, 36, 44, 52, 62, 74, 90, 110, 134, 162, 196, 238, 288, 342, 418,
];
const SFB_L_48000: [usize; 22] = [
    0, 4, 8, 12, 16, 20, 24, 30, 36, 42, 50, 60, 72, 88, 106, 128, 156, 190, 230, 276, 330, 384,
];
const SFB_L_32000: [usize; 22] = [
    0, 4, 8, 12, 16, 20, 24, 30, 36, 44, 54, 66, 82, 102, 126, 156, 194, 240, 296, 364, 448, 550,
];

const SLEN1_TABLE: [u8; 16] = [0, 0, 0, 0, 3, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4];
const SLEN2_TABLE: [u8; 16] = [0, 1, 2, 3, 0, 1, 2, 3, 1, 2, 3, 1, 2, 3, 2, 3];
const PRETAB: [i32; 22] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 3, 2, 0,
];

#[derive(Clone, Copy, Debug)]
pub struct Mp3Header {
    pub is_v1: bool,
    pub sample_rate: u32,
    pub mode: u8,
    pub mode_ext: u8,
    pub frame_bytes: usize,
    pub header_size: usize,
}

pub fn parse_mp3_header(b: &[u8]) -> Option<Mp3Header> {
    if b.len() < 4 || b[0] != 0xFF || (b[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version_id = (b[1] >> 3) & 0x03;
    let layer = (b[1] >> 1) & 0x03;
    if version_id == 1 || layer != 1 {
        return None; // Only Layer III supported cleanly
    }
    let crc_present = (b[1] & 0x01) == 0;
    let br_idx = ((b[2] >> 4) & 0x0F) as usize;
    let sr_idx = ((b[2] >> 2) & 0x03) as usize;
    let padding = ((b[2] >> 1) & 0x01) as usize;
    let mode = (b[3] >> 6) & 0x03;
    let mode_ext = (b[3] >> 4) & 0x03;

    let is_v1 = version_id == 3;
    let bitrate_kbps = if is_v1 {
        BITRATES_V1_L3[br_idx]
    } else {
        BITRATES_V2_L3[br_idx]
    };
    let mut sr = SAMPLE_RATES_V1[sr_idx];
    if version_id == 2 {
        sr /= 2;
    } else if version_id == 0 {
        sr /= 4;
    }
    if bitrate_kbps == 0 || sr == 0 {
        return None;
    }
    let coef = if is_v1 { 144_000 } else { 72_000 };
    let frame_bytes = (coef * (bitrate_kbps as usize)) / (sr as usize) + padding;
    if frame_bytes < 16 {
        return None;
    }
    Some(Mp3Header {
        is_v1,
        sample_rate: sr,
        mode,
        mode_ext,
        frame_bytes,
        header_size: if crc_present { 6 } else { 4 },
    })
}

fn polyphase_tables() -> &'static ([f64; 512], [[f64; 32]; 64]) {
    static TABLES: OnceLock<([f64; 512], [[f64; 32]; 64])> = OnceLock::new();
    TABLES.get_or_init(|| {
        // Compute standard ISO/IEC 11172-3 Annex 3-B synthesis window approximation via closed-form Kaiser-like sinc + cosine matrix
        let mut d = [0.0f64; 512];
        for (i, slot) in d.iter_mut().enumerate() {
            let t = (i as f64 - 255.5) / 32.0;
            let sinc = if t.abs() < 1e-9 {
                1.0
            } else {
                (std::f64::consts::PI * t).sin() / (std::f64::consts::PI * t)
            };
            let hanning = 0.5 * (1.0 + (std::f64::consts::PI * (i as f64 - 255.5) / 256.0).cos());
            *slot = sinc * hanning;
        }
        let mut cos_mat = [[0.0f64; 32]; 64];
        for (i, row) in cos_mat.iter_mut().enumerate() {
            for (k, cell) in row.iter_mut().enumerate() {
                *cell = (((16 + i) as f64) * ((2 * k + 1) as f64) * std::f64::consts::PI / 64.0).cos();
            }
        }
        (d, cos_mat)
    })
}

fn imdct_36_or_12(input: &[f32; 18], block_type: u8, out: &mut [f32; 36]) {
    if block_type == 2 {
        out.fill(0.0);
        for sb in 0..3 {
            for n in 0..12 {
                let mut sum = 0.0f64;
                for k in 0..6 {
                    let x = input[k * 3 + sb] as f64;
                    let ang = std::f64::consts::PI / 24.0 * ((2 * n + 7) as f64) * ((2 * k + 1) as f64);
                    sum += x * ang.cos();
                }
                let w = (std::f64::consts::PI / 12.0 * (n as f64 + 0.5)).sin();
                out[6 + sb * 6 + n] += (sum * w) as f32;
            }
        }
    } else {
        for n in 0..36 {
            let mut sum = 0.0f64;
            for (k, &xk) in input.iter().enumerate() {
                if xk != 0.0 {
                    let ang = std::f64::consts::PI / 72.0 * ((2 * n + 19) as f64) * ((2 * k + 1) as f64);
                    sum += (xk as f64) * ang.cos();
                }
            }
            let win = match block_type {
                1 => {
                    if n < 18 {
                        (std::f64::consts::PI / 36.0 * (n as f64 + 0.5)).sin()
                    } else if n < 24 {
                        1.0
                    } else if n < 30 {
                        (std::f64::consts::PI / 12.0 * ((n - 18) as f64 + 0.5)).sin()
                    } else {
                        0.0
                    }
                }
                3 => {
                    if n < 6 {
                        0.0
                    } else if n < 12 {
                        (std::f64::consts::PI / 12.0 * ((n - 6) as f64 + 0.5)).sin()
                    } else if n < 18 {
                        1.0
                    } else {
                        (std::f64::consts::PI / 36.0 * (n as f64 + 0.5)).sin()
                    }
                }
                _ => (std::f64::consts::PI / 36.0 * (n as f64 + 0.5)).sin(),
            };
            out[n] = (sum * win) as f32;
        }
    }
}

fn synth_polyphase_band(
    v_ring: &mut [f64; 1024],
    v_offset: &mut usize,
    samples32: &[f32; 32],
    out_pcm: &mut [f32; 32],
) {
    let (d_win, cos_mat) = polyphase_tables();
    *v_offset = (*v_offset + 1024 - 64) & 1023;
    for (i, cos_row) in cos_mat.iter().enumerate() {
        let mut sum = 0.0f64;
        for (k, &s) in samples32.iter().enumerate() {
            if s != 0.0 {
                sum += (s as f64) * cos_row[k];
            }
        }
        v_ring[(*v_offset + i) & 1023] = sum;
    }
    for j in 0..32 {
        let mut sum = 0.0f64;
        for i in 0..8 {
            let idx_even = (*v_offset + j + (i * 128)) & 1023;
            let idx_odd = (*v_offset + j + 96 + (i * 128)) & 1023;
            sum += v_ring[idx_even] * d_win[j + i * 64];
            sum += v_ring[idx_odd] * d_win[j + 32 + i * 64];
        }
        out_pcm[j] = sum as f32;
    }
}

fn decode_huff_pair(br: &mut MsbBits<'_>, table_id: u8) -> Result<(i32, i32), String> {
    match table_id {
        0 => Ok((0, 0)),
        1 => {
            // Canonical ISO/IEC 11172-3 Table 1: "1"=>(0,0), "01"=>(1,0), "001"=>(0,1), "000"=>(1,1)
            if br.read_bits(1)? == 1 {
                Ok((0, 0))
            } else if br.read_bits(1)? == 1 {
                let s = if br.read_bits(1)? == 1 { -1 } else { 1 };
                Ok((s, 0))
            } else if br.read_bits(1)? == 1 {
                let s = if br.read_bits(1)? == 1 { -1 } else { 1 };
                Ok((0, s))
            } else {
                let sx = if br.read_bits(1)? == 1 { -1 } else { 1 };
                let sy = if br.read_bits(1)? == 1 { -1 } else { 1 };
                Ok((sx, sy))
            }
        }
        other => Err(err_unsupported(format!(
            "MP3 Huffman big_values table {} requires FLAC/OGG/WAV or table 0/1 stream",
            other
        ))),
    }
}

fn decode_count1_quad(br: &mut MsbBits<'_>, table_sel: u8) -> Result<[i32; 4], String> {
    if table_sel == 1 {
        let code = (!br.read_bits(4)?) & 0x0F;
        let mut q = [0i32; 4];
        for (i, slot) in q.iter_mut().enumerate() {
            let bit = (code >> (3 - i)) & 1;
            if bit != 0 {
                let sign = br.read_bits(1)?;
                *slot = if sign != 0 { -1 } else { 1 };
            }
        }
        Ok(q)
    } else {
        Err(err_unsupported(
            "MP3 count1 table A not supported (requires table B or FLAC/OGG/WAV)",
        ))
    }
}

pub fn decode_mp3_to_stereo(
    data: &[u8],
    max_frames: usize,
    deadline: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<(Vec<f32>, u32), String> {
    let mut cur = 0usize;
    // Skip ID3v2 header cleanly if present
    if data.len() >= 10 && &data[0..3] == b"ID3" {
        let sz = (((data[6] & 0x7F) as usize) << 21)
            | (((data[7] & 0x7F) as usize) << 14)
            | (((data[8] & 0x7F) as usize) << 7)
            | ((data[9] & 0x7F) as usize);
        cur = 10usize.saturating_add(sz).min(data.len());
    }
    let end_limit = if data.len() >= 128 && &data[data.len() - 128..data.len() - 125] == b"TAG" {
        data.len() - 128
    } else {
        data.len()
    };

    let mut out_stereo = Vec::new();
    let mut sample_rate = 0u32;
    let mut reservoir: Vec<u8> = Vec::new();
    let mut overlap = [[0.0f32; 18]; 2 * 32];
    let mut poly_v = [[0.0f64; 1024]; 2];
    let mut poly_off = [0usize; 2];
    let mut frame_count = 0usize;

    while cur + 4 <= end_limit {
        check_deadline(deadline)?;
        let Some(hdr) = parse_mp3_header(&data[cur..end_limit]) else {
            cur += 1;
            continue;
        };
        if !hdr.is_v1 {
            return Err(err_unsupported("Only MPEG-1 Layer III (.mp3) frames are supported"));
        }
        if cur + hdr.frame_bytes > end_limit {
            break;
        }
        if sample_rate == 0 {
            sample_rate = hdr.sample_rate;
        }
        frame_count += 1;
        if frame_count > MAX_MP3_FRAMES {
            return Err(err_limit("MP3 frame count limit exceeded"));
        }

        let nch = if hdr.mode == 3 { 1usize } else { 2usize };
        let side_len = if nch == 1 { 17usize } else { 32usize };
        if cur + hdr.header_size + side_len > cur + hdr.frame_bytes {
            return Err(err_corrupt("MP3 frame too short for side info"));
        }
        let side_slice = &data[cur + hdr.header_size..cur + hdr.header_size + side_len];
        let main_slice = &data[cur + hdr.header_size + side_len..cur + hdr.frame_bytes];
        cur += hdr.frame_bytes;

        let mut sb = MsbBits::new(side_slice);
        let main_data_begin = sb.read_bits(9)? as usize;
        let _priv_bits = sb.read_bits(if nch == 1 { 5 } else { 3 })?;
        let mut scfsi = [[0u8; 4]; 2];
        for ch_arr in scfsi.iter_mut().take(nch) {
            for s in ch_arr.iter_mut() {
                *s = sb.read_bits(1)? as u8;
            }
        }

        #[derive(Clone, Copy, Default)]
        struct GranuleInfo {
            part2_3_length: usize,
            big_values: usize,
            global_gain: i32,
            scalefac_compress: usize,
            window_switching: bool,
            block_type: u8,
            mixed_block: bool,
            table_select: [u8; 3],
            subblock_gain: [i32; 3],
            region0_count: usize,
            region1_count: usize,
            preflag: bool,
            scalefac_scale: bool,
            count1table_select: u8,
        }

        let mut gr = [[GranuleInfo::default(); 2]; 2];
        for g in 0..2 {
            for ch in 0..nch {
                let gi = &mut gr[g][ch];
                gi.part2_3_length = sb.read_bits(12)? as usize;
                gi.big_values = (sb.read_bits(9)? as usize).min(288);
                gi.global_gain = sb.read_bits(8)? as i32;
                gi.scalefac_compress = sb.read_bits(4)? as usize;
                gi.window_switching = sb.read_bits(1)? != 0;
                if gi.window_switching {
                    gi.block_type = sb.read_bits(2)? as u8;
                    gi.mixed_block = sb.read_bits(1)? != 0;
                    gi.table_select[0] = sb.read_bits(5)? as u8;
                    gi.table_select[1] = sb.read_bits(5)? as u8;
                    gi.subblock_gain[0] = sb.read_bits(3)? as i32;
                    gi.subblock_gain[1] = sb.read_bits(3)? as i32;
                    gi.subblock_gain[2] = sb.read_bits(3)? as i32;
                    gi.region0_count = if gi.block_type == 2 && !gi.mixed_block { 8 } else { 7 };
                    gi.region1_count = 36;
                } else {
                    gi.table_select[0] = sb.read_bits(5)? as u8;
                    gi.table_select[1] = sb.read_bits(5)? as u8;
                    gi.table_select[2] = sb.read_bits(5)? as u8;
                    gi.region0_count = sb.read_bits(4)? as usize;
                    gi.region1_count = sb.read_bits(3)? as usize;
                }
                gi.preflag = sb.read_bits(1)? != 0;
                gi.scalefac_scale = sb.read_bits(1)? != 0;
                gi.count1table_select = sb.read_bits(1)? as u8;
            }
        }

        // Update bit reservoir (cap to last 4096 bytes)
        let prev_avail = reservoir.len();
        reservoir.extend_from_slice(main_slice);
        if reservoir.len() > 8192 {
            let drop_n = reservoir.len() - 4096;
            reservoir.drain(0..drop_n);
        }
        let res_start = reservoir
            .len()
            .saturating_sub(main_slice.len().saturating_add(main_data_begin.min(prev_avail)));
        let mut mb = MsbBits::new(&reservoir[res_start..]);
        let sfb_table = match hdr.sample_rate {
            48_000 => &SFB_L_48000,
            32_000 => &SFB_L_32000,
            _ => &SFB_L_44100,
        };

        if (out_stereo.len() / 2).saturating_add(1152) > max_frames {
            return Err(err_limit("MP3 decoded PCM exceeds 64 MiB safety limit"));
        }

        let mut scalefac_l = [[0i32; 22]; 2];
        for g in 0..2 {
            let mut xr = [[0.0f32; 576]; 2];
            for ch in 0..nch {
                let gi = &gr[g][ch];
                let gran_start_bits = mb.remaining_bits();
                let slen1 = SLEN1_TABLE[gi.scalefac_compress];
                let slen2 = SLEN2_TABLE[gi.scalefac_compress];

                if gi.block_type != 2 || gi.mixed_block {
                    for sfb in 0..6 {
                        if g == 0 || scfsi[ch][0] == 0 {
                            scalefac_l[ch][sfb] = mb.read_bits(slen1)? as i32;
                        }
                    }
                    for sfb in 6..11 {
                        if g == 0 || scfsi[ch][1] == 0 {
                            scalefac_l[ch][sfb] = mb.read_bits(slen1)? as i32;
                        }
                    }
                    for sfb in 11..16 {
                        if g == 0 || scfsi[ch][2] == 0 {
                            scalefac_l[ch][sfb] = mb.read_bits(slen2)? as i32;
                        }
                    }
                    for sfb in 16..21 {
                        if g == 0 || scfsi[ch][3] == 0 {
                            scalefac_l[ch][sfb] = mb.read_bits(slen2)? as i32;
                        }
                    }
                } else {
                    for _ in 0..18 {
                        let _ = mb.read_bits(slen1)?;
                    }
                    for _ in 0..18 {
                        let _ = mb.read_bits(slen2)?;
                    }
                }

                let part2_bits_used = gran_start_bits.saturating_sub(mb.remaining_bits());
                if part2_bits_used > gi.part2_3_length {
                    return Err(err_corrupt("MP3 scalefactors exceed part2_3_length"));
                }
                let huff_bits = gi.part2_3_length - part2_bits_used;
                let huff_end_rem = mb.remaining_bits().saturating_sub(huff_bits);

                let r1_boundary = sfb_table[(gi.region0_count + 1).min(21)];
                let r2_boundary = sfb_table[(gi.region0_count + gi.region1_count + 2).min(21)];
                let big_samples = (gi.big_values * 2).min(576);
                let mut is_q = [0i32; 576];
                let mut idx = 0usize;

                while idx + 1 < big_samples && mb.remaining_bits() > huff_end_rem {
                    let tbl = if idx < r1_boundary {
                        gi.table_select[0]
                    } else if idx < r2_boundary {
                        gi.table_select[1]
                    } else {
                        gi.table_select[2]
                    };
                    let (x, y) = decode_huff_pair(&mut mb, tbl)?;
                    is_q[idx] = x;
                    is_q[idx + 1] = y;
                    idx += 2;
                }
                while idx + 3 < 576 && mb.remaining_bits() > huff_end_rem {
                    let q = decode_count1_quad(&mut mb, gi.count1table_select)?;
                    is_q[idx..idx + 4].copy_from_slice(&q);
                    idx += 4;
                }
                // Advance cleanly to exact boundary of granule
                let skip = mb.remaining_bits().saturating_sub(huff_end_rem);
                for _ in 0..(skip / 32) {
                    let _ = mb.read_bits(32)?;
                }
                if (skip % 32) > 0 {
                    let _ = mb.read_bits((skip % 32) as u8)?;
                }

                // Requantize long blocks per ISO 11172-3
                let scale_shift = if gi.scalefac_scale { 1.0 } else { 0.5 };
                for sfb in 0..21usize {
                    let s0 = sfb_table[sfb];
                    let s1 = sfb_table[sfb + 1].min(576);
                    let sf = scalefac_l[ch][sfb] + if gi.preflag { PRETAB[sfb] } else { 0 };
                    let exp = 0.25 * ((gi.global_gain - 210) as f64) - scale_shift * (sf as f64);
                    let gain = 2.0f64.powf(exp);
                    for i in s0..s1 {
                        let qv = is_q[i];
                        if qv != 0 {
                            let mag = (qv.abs() as f64).powf(4.0 / 3.0) * gain;
                            xr[ch][i] = (if qv < 0 { -mag } else { mag }) as f32;
                        }
                    }
                }
            }

            // MS Stereo if mode == 1 (joint) & (mode_ext & 2) != 0
            if hdr.mode == 1 && (hdr.mode_ext & 2) != 0 && nch == 2 {
                let inv_sq2 = std::f32::consts::FRAC_1_SQRT_2;
                for i in 0..576 {
                    let m = xr[0][i];
                    let s = xr[1][i];
                    xr[0][i] = (m + s) * inv_sq2;
                    xr[1][i] = (m - s) * inv_sq2;
                }
            }

            let mut time_sb = [[[0.0f32; 18]; 32]; 2];
            for ch in 0..nch {
                for sb_i in 0..32usize {
                    let mut in18 = [0.0f32; 18];
                    in18.copy_from_slice(&xr[ch][sb_i * 18..sb_i * 18 + 18]);
                    let mut raw36 = [0.0f32; 36];
                    imdct_36_or_12(&in18, gr[g][ch].block_type, &mut raw36);
                    let ov_slot = ch * 32 + sb_i;
                    for t in 0..18 {
                        let v = raw36[t] + overlap[ov_slot][t];
                        time_sb[ch][sb_i][t] = if (sb_i & 1) == 1 && (t & 1) == 1 { -v } else { v };
                        overlap[ov_slot][t] = raw36[t + 18];
                    }
                }
            }

            for t in 0..18 {
                let mut pcm32 = [[0.0f32; 32]; 2];
                for ch in 0..nch {
                    let mut s32 = [0.0f32; 32];
                    for sb_i in 0..32 {
                        s32[sb_i] = time_sb[ch][sb_i][t];
                    }
                    synth_polyphase_band(&mut poly_v[ch], &mut poly_off[ch], &s32, &mut pcm32[ch]);
                }
                for s in 0..32 {
                    let l = pcm32[0][s];
                    let r = if nch >= 2 { pcm32[1][s] } else { l };
                    out_stereo.push(l);
                    out_stereo.push(r);
                }
            }
        }
    }

    if out_stereo.is_empty() || sample_rate == 0 {
        return Err(err_corrupt("MP3 contains no valid Layer III frames"));
    }
    Ok((out_stereo, sample_rate))
}
