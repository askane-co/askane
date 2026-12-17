use crate::media::{check_deadline, err_corrupt, err_limit};

const MAX_FLAC_CHANNELS: usize = 8;
const MAX_FLAC_BLOCK: usize = 65_535;
const MAX_FLAC_FRAMES: usize = 500_000;

pub struct MsbBits<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> MsbBits<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    pub fn byte_pos(&self) -> usize {
        self.bit_pos / 8
    }

    pub fn align_to_byte(&mut self) {
        let rem = self.bit_pos & 7;
        if rem != 0 {
            self.bit_pos += 8 - rem;
        }
    }

    pub fn remaining_bits(&self) -> usize {
        self.data.len().saturating_mul(8).saturating_sub(self.bit_pos)
    }

    #[inline]
    pub fn read_bits(&mut self, n: u8) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        if n > 32 || (n as usize) > self.remaining_bits() {
            return Err(err_corrupt("FLAC unexpected EOF in bitstream"));
        }
        let mut out = 0u32;
        for _ in 0..n {
            let b = self.data[self.bit_pos >> 3];
            let bit = (b >> (7 - (self.bit_pos & 7))) & 1;
            out = (out << 1) | (bit as u32);
            self.bit_pos += 1;
        }
        Ok(out)
    }

    #[inline]
    pub fn read_signed(&mut self, n: u8) -> Result<i32, String> {
        if n == 0 {
            return Ok(0);
        }
        let raw = self.read_bits(n)?;
        let shift = 32u32.saturating_sub(n as u32);
        Ok(((raw << shift) as i32) >> shift)
    }

    pub fn read_unary_ones_stopped_by_zero(&mut self) -> Result<u32, String> {
        let mut count = 0u32;
        loop {
            if count > 1_048_576 {
                return Err(err_corrupt("FLAC unary residual exceeds limit"));
            }
            if self.read_bits(1)? == 1 {
                return Ok(count);
            }
            count += 1;
        }
    }
}

fn read_utf8_vint(data: &[u8], cur: &mut usize) -> Result<u64, String> {
    let b0 = *data.get(*cur).ok_or_else(|| err_corrupt("FLAC truncated frame number"))?;
    *cur += 1;
    if (b0 & 0x80) == 0 {
        return Ok(b0 as u64);
    }
    let ones = (!b0).leading_zeros() as usize;
    if !(2..=7).contains(&ones) {
        return Err(err_corrupt("FLAC invalid UTF-8 frame number"));
    }
    let mut val = (b0 & (0xFFu8 >> (ones + 1))) as u64;
    for _ in 1..ones {
        let bx = *data.get(*cur).ok_or_else(|| err_corrupt("FLAC truncated UTF-8 frame number"))?;
        *cur += 1;
        if (bx & 0xC0) != 0x80 {
            return Err(err_corrupt("FLAC invalid continuation byte"));
        }
        val = (val << 6) | ((bx & 0x3F) as u64);
    }
    Ok(val)
}

fn flac_crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in bytes {
        crc ^= b;
        for _ in 0..8 {
            crc = if (crc & 0x80) != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn decode_rice_partitioned(
    br: &mut MsbBits<'_>,
    block_size: usize,
    predictor_order: usize,
    is_rice2: bool,
    out: &mut [i32],
) -> Result<(), String> {
    let p_order = br.read_bits(4)? as usize;
    if p_order > 15 {
        return Err(err_corrupt("FLAC Rice partition order > 15"));
    }
    let partitions = 1usize << p_order;
    if block_size % partitions != 0 {
        return Err(err_corrupt("FLAC block size not divisible by partition count"));
    }
    let part_len = block_size / partitions;
    if part_len < predictor_order {
        return Err(err_corrupt("FLAC partition smaller than predictor order"));
    }
    let param_bits = if is_rice2 { 5u8 } else { 4u8 };
    let escape = if is_rice2 { 31u32 } else { 15u32 };

    let mut pos = predictor_order;
    for p in 0..partitions {
        let count = if p == 0 {
            part_len - predictor_order
        } else {
            part_len
        };
        let param = br.read_bits(param_bits)?;
        if param == escape {
            let bps = br.read_bits(5)? as u8;
            for _ in 0..count {
                if pos >= out.len() {
                    return Err(err_corrupt("FLAC residual write overflow"));
                }
                out[pos] = br.read_signed(bps)?;
                pos += 1;
            }
        } else {
            let k = param as u8;
            for _ in 0..count {
                if pos >= out.len() {
                    return Err(err_corrupt("FLAC residual write overflow"));
                }
                let q = br.read_unary_ones_stopped_by_zero()?;
                let r = br.read_bits(k)?;
                let folded = (q << k) | r;
                let signed = ((folded >> 1) as i32) ^ -((folded & 1) as i32);
                out[pos] = signed;
                pos += 1;
            }
        }
    }
    Ok(())
}

fn decode_subframe(
    br: &mut MsbBits<'_>,
    block_size: usize,
    bps: u8,
    out: &mut [i32],
) -> Result<(), String> {
    let hdr = br.read_bits(8)? as u8;
    if (hdr & 0x80) != 0 {
        return Err(err_corrupt("FLAC subframe pad bit non-zero"));
    }
    let kind = (hdr >> 1) & 0x3F;
    let wasted = if (hdr & 0x01) != 0 {
        (br.read_unary_ones_stopped_by_zero()? + 1).min(31) as u8
    } else {
        0
    };
    let eff_bps = bps.saturating_sub(wasted);
    if eff_bps == 0 || eff_bps > 32 {
        return Err(err_corrupt("FLAC invalid effective subframe bit depth"));
    }

    if kind == 0 {
        let val = br.read_signed(eff_bps)?;
        for s in out.iter_mut().take(block_size) {
            *s = val;
        }
    } else if kind == 1 {
        for s in out.iter_mut().take(block_size) {
            *s = br.read_signed(eff_bps)?;
        }
    } else if (8..=12).contains(&kind) {
        let order = (kind - 8) as usize;
        if order > block_size {
            return Err(err_corrupt("FLAC FIXED order exceeds block size"));
        }
        for s in out.iter_mut().take(order) {
            *s = br.read_signed(eff_bps)?;
        }
        let coding = br.read_bits(2)?;
        if coding > 1 {
            return Err(err_corrupt("FLAC reserved residual coding method"));
        }
        decode_rice_partitioned(br, block_size, order, coding == 1, out)?;
        for i in order..block_size {
            let pred: i64 = match order {
                0 => 0,
                1 => out[i - 1] as i64,
                2 => 2 * (out[i - 1] as i64) - (out[i - 2] as i64),
                3 => 3 * (out[i - 1] as i64) - 3 * (out[i - 2] as i64) + (out[i - 3] as i64),
                _ => {
                    4 * (out[i - 1] as i64)
                        - 6 * (out[i - 2] as i64)
                        + 4 * (out[i - 3] as i64)
                        - (out[i - 4] as i64)
                }
            };
            out[i] = pred.saturating_add(out[i] as i64) as i32;
        }
    } else if (32..=63).contains(&kind) {
        let order = (kind - 31) as usize;
        if order > block_size {
            return Err(err_corrupt("FLAC LPC order exceeds block size"));
        }
        for s in out.iter_mut().take(order) {
            *s = br.read_signed(eff_bps)?;
        }
        let qlp_prec = (br.read_bits(4)? + 1) as u8;
        if qlp_prec > 15 {
            return Err(err_corrupt("FLAC invalid QLP precision 16"));
        }
        let shift = br.read_signed(5)?;
        if shift < 0 {
            return Err(err_corrupt("FLAC negative LPC shift unsupported"));
        }
        let mut coeffs = [0i32; 32];
        for c in coeffs.iter_mut().take(order) {
            *c = br.read_signed(qlp_prec)?;
        }
        let coding = br.read_bits(2)?;
        if coding > 1 {
            return Err(err_corrupt("FLAC reserved residual coding method"));
        }
        decode_rice_partitioned(br, block_size, order, coding == 1, out)?;
        for i in order..block_size {
            let mut sum = 0i64;
            for (j, &c) in coeffs.iter().take(order).enumerate() {
                sum += (c as i64) * (out[i - 1 - j] as i64);
            }
            out[i] = ((sum >> shift).saturating_add(out[i] as i64)) as i32;
        }
    } else {
        return Err(err_corrupt(format!("FLAC unsupported subframe type {}", kind)));
    }

    if wasted > 0 {
        for s in out.iter_mut().take(block_size) {
            *s = s.wrapping_shl(wasted as u32);
        }
    }
    Ok(())
}

pub fn decode_flac_to_stereo(
    data: &[u8],
    max_frames: usize,
    deadline: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<(Vec<f32>, u32), String> {
    if data.len() < 42 || &data[0..4] != b"fLaC" {
        return Err(err_corrupt("Invalid FLAC signature (expected 'fLaC')"));
    }
    let mut cur = 4usize;
    let mut stream_rate = 0u32;
    let mut stream_ch = 0usize;
    let mut stream_bps = 0u8;
    let mut got_info = false;

    loop {
        if cur + 4 > data.len() {
            return Err(err_corrupt("FLAC truncated metadata block header"));
        }
        let b0 = data[cur];
        let is_last = (b0 & 0x80) != 0;
        let btype = b0 & 0x7F;
        let blen = ((data[cur + 1] as usize) << 16)
            | ((data[cur + 2] as usize) << 8)
            | (data[cur + 3] as usize);
        cur += 4;
        if cur.saturating_add(blen) > data.len() {
            return Err(err_corrupt("FLAC metadata block exceeds input bounds"));
        }
        if btype == 0 {
            if blen < 34 {
                return Err(err_corrupt("FLAC STREAMINFO too short"));
            }
            let si = &data[cur..cur + blen];
            let r_ch_bps = u32::from_be_bytes([0, si[10], si[11], si[12]]);
            stream_rate = (r_ch_bps >> 4) & 0xFFFFF;
            stream_ch = (((r_ch_bps >> 1) & 0x07) as usize) + 1;
            let bps_hi = (r_ch_bps & 1) as u8;
            let bps_lo = (si[13] >> 4) & 0x0F;
            stream_bps = (bps_hi << 4 | bps_lo) + 1;
            got_info = true;
        }
        cur += blen;
        if is_last {
            break;
        }
    }

    if !got_info || stream_rate == 0 || stream_rate > 384_000 || !(1..=MAX_FLAC_CHANNELS).contains(&stream_ch) || !(4..=32).contains(&stream_bps) {
        return Err(err_corrupt("FLAC invalid or missing STREAMINFO parameters"));
    }

    let mut out_stereo = Vec::new();
    let mut ch_bufs: Vec<Vec<i32>> = Vec::new();
    let mut frame_count = 0usize;

    while cur + 4 <= data.len() {
        check_deadline(deadline)?;
        frame_count += 1;
        if frame_count > MAX_FLAC_FRAMES {
            return Err(err_limit("FLAC frame count limit exceeded"));
        }
        let f_start = cur;
        let sync = u16::from_be_bytes([data[cur], data[cur + 1]]);
        if (sync & 0xFFFE) != 0xFFF8 {
            return Err(err_corrupt("FLAC missing frame sync code"));
        }
        let b2 = data[cur + 2];
        let b3 = data[cur + 3];
        let bs_code = (b2 >> 4) & 0x0F;
        let sr_code = b2 & 0x0F;
        let ch_assign = (b3 >> 4) & 0x0F;
        let bps_code = (b3 >> 1) & 0x07;
        if (b3 & 0x01) != 0 {
            return Err(err_corrupt("FLAC frame reserved bit non-zero"));
        }
        cur += 4;

        let _ = read_utf8_vint(data, &mut cur)?;

        let block_size = match bs_code {
            1 => 192,
            2..=5 => 576 * (1usize << (bs_code - 2)),
            6 => {
                let v = *data.get(cur).ok_or_else(|| err_corrupt("FLAC truncated blocksize8"))?;
                cur += 1;
                (v as usize) + 1
            }
            7 => {
                let s = data.get(cur..cur + 2).ok_or_else(|| err_corrupt("FLAC truncated blocksize16"))?;
                cur += 2;
                (u16::from_be_bytes([s[0], s[1]]) as usize) + 1
            }
            8..=15 => 256 * (1usize << (bs_code - 8)),
            _ => return Err(err_corrupt("FLAC reserved blocksize code")),
        };
        if block_size == 0 || block_size > MAX_FLAC_BLOCK {
            return Err(err_corrupt("FLAC invalid block size"));
        }

        let _frame_sr = match sr_code {
            0 => stream_rate,
            1 => 88_200,
            2 => 176_400,
            3 => 192_000,
            4 => 8_000,
            5 => 16_000,
            6 => 22_050,
            7 => 24_000,
            8 => 32_000,
            9 => 44_100,
            10 => 48_000,
            11 => 96_000,
            12 => {
                let v = *data.get(cur).ok_or_else(|| err_corrupt("FLAC truncated sr8"))? as u32;
                cur += 1;
                v * 1000
            }
            13 => {
                let s = data.get(cur..cur + 2).ok_or_else(|| err_corrupt("FLAC truncated sr16"))?;
                cur += 2;
                u16::from_be_bytes([s[0], s[1]]) as u32
            }
            14 => {
                let s = data.get(cur..cur + 2).ok_or_else(|| err_corrupt("FLAC truncated sr16x10"))?;
                cur += 2;
                (u16::from_be_bytes([s[0], s[1]]) as u32) * 10
            }
            _ => return Err(err_corrupt("FLAC invalid sample rate code 15")),
        };

        let expected_crc8 = *data.get(cur).ok_or_else(|| err_corrupt("FLAC missing header CRC-8"))?;
        if flac_crc8(&data[f_start..cur]) != expected_crc8 {
            return Err(err_corrupt("FLAC frame header CRC-8 mismatch"));
        }
        cur += 1;

        let frame_bps = match bps_code {
            0 => stream_bps,
            1 => 8,
            2 => 12,
            4 => 16,
            5 => 20,
            6 => 24,
            7 => 32,
            _ => return Err(err_corrupt("FLAC reserved sample size code")),
        };
        let frame_ch = if ch_assign <= 7 {
            (ch_assign as usize) + 1
        } else if ch_assign <= 10 {
            2
        } else {
            return Err(err_corrupt("FLAC reserved channel assignment"));
        };
        if (out_stereo.len() / 2).saturating_add(block_size) > max_frames {
            return Err(err_limit("FLAC decoded PCM exceeds 64 MiB safety limit"));
        }

        if ch_bufs.len() < frame_ch {
            ch_bufs.resize_with(frame_ch, Vec::new);
        }
        for cb in ch_bufs.iter_mut().take(frame_ch) {
            if cb.len() < block_size {
                cb.resize(block_size, 0);
            }
        }

        let mut br = MsbBits::new(&data[cur..]);
        for c in 0..frame_ch {
            let sub_bps = match (ch_assign, c) {
                (8, 1) | (9, 0) | (10, 1) => frame_bps + 1,
                _ => frame_bps,
            };
            decode_subframe(&mut br, block_size, sub_bps, &mut ch_bufs[c])?;
        }
        br.align_to_byte();
        cur += br.byte_pos();
        if cur + 2 > data.len() {
            return Err(err_corrupt("FLAC missing frame CRC-16 footer"));
        }
        cur += 2; // Skip 16-bit footer CRC

        let scale = 1.0f32 / ((1u64 << (frame_bps - 1)) as f32);
        match ch_assign {
            8 => {
                // Left / Side -> Right = Left - Side
                for i in 0..block_size {
                    let l = ch_bufs[0][i];
                    let r = l - ch_bufs[1][i];
                    out_stereo.push((l as f32) * scale);
                    out_stereo.push((r as f32) * scale);
                }
            }
            9 => {
                // Side / Right -> Left = Right + Side
                for i in 0..block_size {
                    let r = ch_bufs[1][i];
                    let l = r + ch_bufs[0][i];
                    out_stereo.push((l as f32) * scale);
                    out_stereo.push((r as f32) * scale);
                }
            }
            10 => {
                // Mid / Side
                for i in 0..block_size {
                    let side = ch_bufs[1][i];
                    let mid = (ch_bufs[0][i] << 1) + (side & 1);
                    let l = (mid + side) >> 1;
                    let r = (mid - side) >> 1;
                    out_stereo.push((l as f32) * scale);
                    out_stereo.push((r as f32) * scale);
                }
            }
            _ => {
                for i in 0..block_size {
                    let l = (ch_bufs[0][i] as f32) * scale;
                    let r = if frame_ch >= 2 {
                        (ch_bufs[1][i] as f32) * scale
                    } else {
                        l
                    };
                    out_stereo.push(l);
                    out_stereo.push(r);
                }
            }
        }
    }

    if out_stereo.is_empty() {
        return Err(err_corrupt("FLAC contains no audio frames"));
    }
    Ok((out_stereo, stream_rate))
}
