use crate::media::{check_deadline, err_corrupt, err_limit, err_unsupported};

const MAX_OGG_PACKET_BYTES: usize = 8 * 1024 * 1024;
const MAX_VORBIS_CODEBOOKS: usize = 256;
const MAX_VORBIS_FLOORS: usize = 64;
const MAX_VORBIS_RESIDUES: usize = 64;
const MAX_VORBIS_MAPPINGS: usize = 64;
const MAX_VORBIS_MODES: usize = 64;
const MAX_VORBIS_CODEBOOK_ENTRIES: usize = 65_536;

#[inline]
fn ilog(mut v: u32) -> u8 {
    let mut ret = 0u8;
    while v > 0 {
        ret += 1;
        v >>= 1;
    }
    ret
}

struct LsbBits<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> LsbBits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn remaining_bits(&self) -> usize {
        self.data.len().saturating_mul(8).saturating_sub(self.bit_pos)
    }

    fn read_bits(&mut self, n: u8) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        if n > 32 || (n as usize) > self.remaining_bits() {
            return Err(err_corrupt("Vorbis unexpected EOF in bitstream"));
        }
        let mut out = 0u32;
        for i in 0..n {
            let b = self.data[self.bit_pos >> 3];
            let bit = (b >> (self.bit_pos & 7)) & 1;
            out |= (bit as u32) << i;
            self.bit_pos += 1;
        }
        Ok(out)
    }

    fn read_flag(&mut self) -> Result<bool, String> {
        Ok(self.read_bits(1)? != 0)
    }
}

#[inline]
fn float32_unpack(val: u32) -> f32 {
    let mant = (val & 0x1F_FFFF) as f64;
    let sign = (val & 0x8000_0000) != 0;
    let exp = ((val & 0x7FE0_0000) >> 21) as i32;
    let signed_mant = if sign { -mant } else { mant };
    (signed_mant * 2.0f64.powi(exp - 788)) as f32
}

#[derive(Clone, Debug)]
struct HuffNode {
    left: i32,
    right: i32,
    sym: i32,
}

#[derive(Clone, Debug)]
struct Codebook {
    dimensions: usize,
    nodes: Vec<HuffNode>,
    vq: Vec<f32>,
}

impl Codebook {
    fn decode_scalar(&self, br: &mut LsbBits<'_>) -> Result<usize, String> {
        if self.nodes.is_empty() {
            return Err(err_corrupt("Vorbis empty codebook decode"));
        }
        let mut cur = 0usize;
        for _ in 0..36 {
            let nd = self.nodes.get(cur).ok_or_else(|| err_corrupt("Vorbis corrupt huffman node"))?;
            if nd.sym >= 0 {
                return Ok(nd.sym as usize);
            }
            let bit = br.read_bits(1)?;
            let next = if bit == 0 { nd.left } else { nd.right };
            if next < 0 {
                return Err(err_corrupt("Vorbis invalid huffman code"));
            }
            cur = next as usize;
        }
        Err(err_corrupt("Vorbis huffman code length exceeded"))
    }
}

fn build_vorbis_huff_tree(lengths: &[u8]) -> Result<Vec<HuffNode>, String> {
    let mut nodes = vec![HuffNode {
        left: -1,
        right: -1,
        sym: -1,
    }];
    let mut marker = [0u32; 33];
    for (sym, &len) in lengths.iter().enumerate() {
        if len == 0 {
            continue;
        }
        let l = len as usize;
        if l > 32 {
            return Err(err_corrupt("Vorbis codebook length > 32"));
        }
        let entry = marker[l];
        if entry >= (1u32.checked_shl(l as u32).unwrap_or(u32::MAX)) && l < 32 {
            return Err(err_corrupt("Vorbis oversubscribed huffman tree"));
        }
        // Propagate canonical markers per Vorbis spec section 3.2.1
        for i in (1..=l).rev() {
            if (marker[i] & 1) != 0 {
                if i == 1 {
                    marker[1] = marker[1].wrapping_add(1);
                } else {
                    marker[i] = marker[i - 1] << 1;
                }
            } else {
                marker[i] = marker[i].wrapping_add(1);
                for j in (i + 1)..=32 {
                    if (marker[j] >> 1) == marker[j - 1] - 1 {
                        marker[j] = marker[j - 1] << 1;
                    } else {
                        break;
                    }
                }
                break;
            }
        }
        // Note: Standard LSB-first insertion at bit index b in 0..l checks MSB->LSB of `entry`
        let mut cur = 0usize;
        for b in (0..l).rev() {
            let bit = (entry >> b) & 1;
            let next = if bit == 0 { nodes[cur].left } else { nodes[cur].right };
            if next < 0 {
                let new_idx = nodes.len() as i32;
                nodes.push(HuffNode {
                    left: -1,
                    right: -1,
                    sym: -1,
                });
                if bit == 0 {
                    nodes[cur].left = new_idx;
                } else {
                    nodes[cur].right = new_idx;
                }
                cur = new_idx as usize;
            } else {
                cur = next as usize;
            }
        }
        if nodes[cur].sym >= 0 {
            return Err(err_corrupt("Vorbis duplicate huffman prefix"));
        }
        nodes[cur].sym = sym as i32;
    }
    Ok(nodes)
}

fn parse_codebook(br: &mut LsbBits<'_>) -> Result<Codebook, String> {
    if br.read_bits(24)? != 0x56_4342 {
        return Err(err_corrupt("Vorbis codebook sync mismatch"));
    }
    let dimensions = br.read_bits(16)? as usize;
    let entries = br.read_bits(24)? as usize;
    if entries == 0 || entries > MAX_VORBIS_CODEBOOK_ENTRIES {
        return Err(err_limit("Vorbis codebook entries out of limits"));
    }
    let ordered = br.read_flag()?;
    let mut lengths = vec![0u8; entries];
    if ordered {
        let mut cur_len = br.read_bits(5)? as u8 + 1;
        let mut cur_entry = 0usize;
        while cur_entry < entries {
            let bits = ilog((entries - cur_entry) as u32);
            let num = br.read_bits(bits)? as usize;
            if cur_entry + num > entries || cur_len > 32 {
                return Err(err_corrupt("Vorbis ordered codebook length overflow"));
            }
            for s in &mut lengths[cur_entry..cur_entry + num] {
                *s = cur_len;
            }
            cur_entry += num;
            cur_len += 1;
        }
    } else {
        let sparse = br.read_flag()?;
        for s in &mut lengths {
            if sparse {
                if br.read_flag()? {
                    *s = br.read_bits(5)? as u8 + 1;
                }
            } else {
                *s = br.read_bits(5)? as u8 + 1;
            }
        }
    }

    let nodes = build_vorbis_huff_tree(&lengths)?;
    let lookup_type = br.read_bits(4)?;
    let mut vq = Vec::new();
    if lookup_type == 1 || lookup_type == 2 {
        if dimensions == 0 || dimensions > 256 {
            return Err(err_corrupt("Vorbis VQ invalid dimensions"));
        }
        let min_val = float32_unpack(br.read_bits(32)?);
        let delta_val = float32_unpack(br.read_bits(32)?);
        let val_bits = br.read_bits(4)? as u8 + 1;
        let seq_p = br.read_flag()?;
        let lookup_values = if lookup_type == 1 {
            let mut root = 1usize;
            while (root + 1).saturating_pow(dimensions as u32) <= entries {
                root += 1;
            }
            root
        } else {
            entries.saturating_mul(dimensions)
        };
        if lookup_values > 262_144 {
            return Err(err_limit("Vorbis VQ lookup table exceeds limit"));
        }
        let mut mults = Vec::with_capacity(lookup_values);
        for _ in 0..lookup_values {
            mults.push(br.read_bits(val_bits)? as f32);
        }
        if entries.saturating_mul(dimensions) > 1_048_576 {
            return Err(err_limit("Vorbis decoded VQ table exceeds 1M scalars"));
        }
        vq.reserve(entries * dimensions);
        for e in 0..entries {
            let mut last = 0.0f32;
            if lookup_type == 1 {
                let mut div = 1usize;
                for _ in 0..dimensions {
                    let off = (e / div) % lookup_values.max(1);
                    let val = mults[off] * delta_val + min_val + last;
                    vq.push(val);
                    if seq_p {
                        last = val;
                    }
                    div = div.saturating_mul(lookup_values.max(1));
                }
            } else {
                let off_base = e * dimensions;
                for d in 0..dimensions {
                    let val = mults[off_base + d] * delta_val + min_val + last;
                    vq.push(val);
                    if seq_p {
                        last = val;
                    }
                }
            }
        }
    } else if lookup_type != 0 {
        return Err(err_corrupt("Vorbis unsupported lookup_type > 2"));
    }

    Ok(Codebook {
        dimensions,
        nodes,
        vq,
    })
}

#[derive(Clone, Debug)]
struct Floor1Class {
    dim: usize,
    subclasses: usize,
    masterbook: u8,
    subclass_books: [i16; 8],
}

#[derive(Clone, Debug)]
struct Floor1 {
    partition_classes: Vec<u8>,
    classes: Vec<Floor1Class>,
    multiplier: i32,
    x_list: Vec<i32>,
}

fn parse_floor1(br: &mut LsbBits<'_>, num_books: usize) -> Result<Floor1, String> {
    let partitions = br.read_bits(5)? as usize;
    let mut partition_classes = Vec::with_capacity(partitions);
    let mut max_class = 0usize;
    for _ in 0..partitions {
        let c = br.read_bits(4)? as usize;
        max_class = max_class.max(c);
        partition_classes.push(c as u8);
    }
    let mut classes = Vec::with_capacity(max_class + 1);
    for _ in 0..=max_class {
        let dim = br.read_bits(3)? as usize + 1;
        let subclasses = br.read_bits(2)? as usize;
        let masterbook = if subclasses > 0 {
            let b = br.read_bits(8)? as usize;
            if b >= num_books {
                return Err(err_corrupt("Vorbis floor1 masterbook out of range"));
            }
            b as u8
        } else {
            0
        };
        let nsub = 1usize << subclasses;
        let mut subclass_books = [-1i16; 8];
        for sb in subclass_books.iter_mut().take(nsub) {
            let raw = br.read_bits(8)? as i16 - 1;
            if raw >= 0 && (raw as usize) >= num_books {
                return Err(err_corrupt("Vorbis floor1 subclass book out of range"));
            }
            *sb = raw;
        }
        classes.push(Floor1Class {
            dim,
            subclasses,
            masterbook,
            subclass_books,
        });
    }
    let multiplier = br.read_bits(2)? as i32 + 1;
    let rangebits = br.read_bits(4)? as u8;
    let mut x_list = vec![0i32, 1 << rangebits];
    for &cls_idx in &partition_classes {
        let cls = &classes[cls_idx as usize];
        for _ in 0..cls.dim {
            if x_list.len() >= 128 {
                return Err(err_corrupt("Vorbis floor1 X_list exceeds 128 values"));
            }
            x_list.push(br.read_bits(rangebits)? as i32);
        }
    }
    Ok(Floor1 {
        partition_classes,
        classes,
        multiplier,
        x_list,
    })
}

#[derive(Clone, Debug)]
struct ResidueCfg {
    kind: u16,
    begin: usize,
    end: usize,
    partition_size: usize,
    classifications: usize,
    classbook: usize,
    books: Vec<[i16; 8]>,
}

fn parse_residue(br: &mut LsbBits<'_>, kind: u16, num_books: usize) -> Result<ResidueCfg, String> {
    let begin = br.read_bits(24)? as usize;
    let end = br.read_bits(24)? as usize;
    let partition_size = br.read_bits(24)? as usize + 1;
    let classifications = br.read_bits(6)? as usize + 1;
    let classbook = br.read_bits(8)? as usize;
    if classbook >= num_books {
        return Err(err_corrupt("Vorbis residue classbook out of range"));
    }
    let mut cascades = Vec::with_capacity(classifications);
    for _ in 0..classifications {
        let low = br.read_bits(3)?;
        let high = if br.read_flag()? { br.read_bits(5)? } else { 0 };
        cascades.push((high << 3) | low);
    }
    let mut books = Vec::with_capacity(classifications);
    for &c in &cascades {
        let mut stage_books = [-1i16; 8];
        for b in 0..8 {
            if ((c >> b) & 1) != 0 {
                let bk = br.read_bits(8)? as usize;
                if bk >= num_books {
                    return Err(err_corrupt("Vorbis residue book out of range"));
                }
                stage_books[b] = bk as i16;
            }
        }
        books.push(stage_books);
    }
    Ok(ResidueCfg {
        kind,
        begin,
        end,
        partition_size,
        classifications,
        classbook,
        books,
    })
}

#[derive(Clone, Debug)]
struct MappingCfg {
    submaps: usize,
    coupling_mag: Vec<usize>,
    coupling_ang: Vec<usize>,
    mux: Vec<usize>,
    floor_idx: Vec<usize>,
    residue_idx: Vec<usize>,
}

#[derive(Clone, Copy, Debug)]
struct ModeCfg {
    blockflag: bool,
    mapping: usize,
}

#[inline]
fn floor1_from_db(idx: i32) -> f32 {
    let i = idx.clamp(0, 255);
    if i == 0 {
        return 0.0;
    }
    10.0f32.powf(((i - 255) as f32) * (140.0 / 255.0 / 20.0))
}

fn render_point(x0: i32, y0: i32, x1: i32, y1: i32, x: i32) -> i32 {
    let dy = y1 - y0;
    let adx = (x1 - x0).max(1);
    let ady = dy.abs();
    let err = ady * (x - x0);
    let off = err / adx;
    if dy < 0 { y0 - off } else { y0 + off }
}

fn render_line(x0: i32, mut y0: i32, x1: i32, y1: i32, out: &mut [f32]) {
    let dy = y1 - y0;
    let adx = (x1 - x0).max(1);
    let ady = dy.abs();
    let base = dy / adx;
    let sy = if dy < 0 { base - 1 } else { base + 1 };
    let r = ady - base.abs() * adx;
    let mut err = 0i32;
    if (0..out.len() as i32).contains(&x0) {
        out[x0 as usize] *= floor1_from_db(y0);
    }
    for x in (x0 + 1)..x1 {
        err += r;
        if err >= adx {
            err -= adx;
            y0 += sy;
        } else {
            y0 += base;
        }
        if x >= 0 && (x as usize) < out.len() {
            out[x as usize] *= floor1_from_db(y0);
        }
    }
}

fn decode_floor1_packet(
    br: &mut LsbBits<'_>,
    fl: &Floor1,
    books: &[Codebook],
    spectrum_len: usize,
    out_curve: &mut [f32],
) -> Result<bool, String> {
    if !br.read_flag()? {
        for v in out_curve.iter_mut().take(spectrum_len) {
            *v = 0.0;
        }
        return Ok(false);
    }
    let range = [256i32, 128, 86, 64][(fl.multiplier - 1).clamp(0, 3) as usize];
    let range_bits = ilog((range - 1) as u32);
    let n_vals = fl.x_list.len();
    let mut y_vals = vec![0i32; n_vals];
    let mut step2 = vec![false; n_vals];
    y_vals[0] = br.read_bits(range_bits)? as i32;
    y_vals[1] = br.read_bits(range_bits)? as i32;
    step2[0] = true;
    step2[1] = true;

    let mut offset = 2usize;
    for &cls_idx in &fl.partition_classes {
        let cls = &fl.classes[cls_idx as usize];
        let mut cval = 0usize;
        if cls.subclasses > 0 {
            cval = books[cls.masterbook as usize].decode_scalar(br)?;
        }
        for _j in 0..cls.dim {
            if offset >= n_vals {
                break;
            }
            let sb = cval & ((1usize << cls.subclasses) - 1);
            cval >>= cls.subclasses;
            let bk_idx = cls.subclass_books[sb.min(7)];
            if bk_idx >= 0 {
                y_vals[offset] = books[bk_idx as usize].decode_scalar(br)? as i32;
                step2[offset] = true;
            } else {
                y_vals[offset] = 0;
                step2[offset] = false;
            }
            offset += 1;
        }
    }

    // Reconstruct final quantized Y values sorted by X
    let mut order: Vec<usize> = (0..n_vals).collect();
    order.sort_by_key(|&i| fl.x_list[i]);
    let mut final_y = vec![0i32; n_vals];
    final_y[0] = y_vals[0];
    final_y[1] = y_vals[1];

    for i in 2..n_vals {
        let cur_x = fl.x_list[i];
        let mut lo_idx = 0usize;
        let mut hi_idx = 1usize;
        for &oi in &order {
            if oi >= i {
                continue;
            }
            if fl.x_list[oi] <= cur_x {
                lo_idx = oi;
            } else {
                hi_idx = oi;
                break;
            }
        }
        let pred = render_point(
            fl.x_list[lo_idx],
            final_y[lo_idx],
            fl.x_list[hi_idx],
            final_y[hi_idx],
            cur_x,
        );
        let hi_room = range - pred;
        let lo_room = pred;
        let room = hi_room.min(lo_room) * 2;
        let v = y_vals[i];
        if v != 0 {
            step2[lo_idx] = true;
            step2[hi_idx] = true;
            step2[i] = true;
            let wrapped = if v >= room {
                if hi_room > lo_room { v - lo_room } else { -v + hi_room - 1 }
            } else if (v & 1) != 0 {
                -((v + 1) >> 1)
            } else {
                v >> 1
            };
            final_y[i] = (pred + wrapped).clamp(0, range - 1);
        } else {
            step2[i] = false;
            final_y[i] = pred;
        }
    }

    for v in out_curve.iter_mut().take(spectrum_len) {
        *v = 1.0;
    }
    let mut hx = 0i32;
    let mut hy = final_y[0] * fl.multiplier;
    for &oi in &order {
        if step2[oi] {
            let nx = fl.x_list[oi];
            let ny = final_y[oi] * fl.multiplier;
            if nx > hx {
                render_line(hx, hy, nx, ny, &mut out_curve[..spectrum_len]);
                hx = nx;
                hy = ny;
            }
        }
    }
    if hx < spectrum_len as i32 {
        render_line(hx, hy, spectrum_len as i32, hy, &mut out_curve[..spectrum_len]);
    }
    Ok(true)
}

fn decode_residue_vectors(
    br: &mut LsbBits<'_>,
    res: &ResidueCfg,
    books: &[Codebook],
    ch_vecs: &mut [&mut [f32]],
    n_spec: usize,
) -> Result<(), String> {
    let ch_count = ch_vecs.len();
    if ch_count == 0 {
        return Ok(());
    }
    let actual_end = if res.kind == 2 {
        res.end.min(n_spec * ch_count)
    } else {
        res.end.min(n_spec)
    };
    if actual_end <= res.begin || res.partition_size == 0 {
        return Ok(());
    }
    let n_to_read = actual_end - res.begin;
    let parts_to_read = n_to_read / res.partition_size;
    if parts_to_read == 0 {
        return Ok(());
    }
    let class_book = &books[res.classbook];
    let classwords_per_word = class_book.dimensions.max(1);
    let num_part_words = parts_to_read.div_ceil(classwords_per_word);

    let mut classifications: Vec<Vec<usize>> = if res.kind == 2 {
        vec![vec![0usize; parts_to_read]]
    } else {
        vec![vec![0usize; parts_to_read]; ch_count]
    };

    for pass in 0..8usize {
        let mut part_i = 0usize;
        let mut word_i = 0usize;
        while part_i < parts_to_read {
            if pass == 0 {
                if res.kind == 2 {
                    let temp = class_book.decode_scalar(br)?;
                    let mut tmp = temp;
                    for c in (0..classwords_per_word).rev() {
                        let idx = word_i * classwords_per_word + c;
                        if idx < parts_to_read {
                            classifications[0][idx] = tmp % res.classifications;
                        }
                        tmp /= res.classifications;
                    }
                } else {
                    for ch_cls in classifications.iter_mut().take(ch_count) {
                        let mut tmp = class_book.decode_scalar(br)?;
                        for c in (0..classwords_per_word).rev() {
                            let idx = word_i * classwords_per_word + c;
                            if idx < parts_to_read {
                                ch_cls[idx] = tmp % res.classifications;
                            }
                            tmp /= res.classifications;
                        }
                    }
                }
            }
            for _cw in 0..classwords_per_word {
                if part_i >= parts_to_read {
                    break;
                }
                if res.kind == 2 {
                    let cls = classifications[0][part_i];
                    let bk = res.books[cls][pass];
                    if bk >= 0 {
                        let book = &books[bk as usize];
                        if !book.vq.is_empty() {
                            let dim = book.dimensions;
                            let mut off = res.begin + part_i * res.partition_size;
                            let end_off = off + res.partition_size;
                            while off < end_off {
                                let entry = book.decode_scalar(br)?;
                                let base = entry * dim;
                                for d in 0..dim {
                                    let ch = (off + d) % ch_count;
                                    let s_idx = (off + d) / ch_count;
                                    if s_idx < n_spec {
                                        ch_vecs[ch][s_idx] += book.vq[base + d];
                                    }
                                }
                                off += dim;
                            }
                        }
                    }
                } else {
                    for ch in 0..ch_count {
                        let cls = classifications[ch][part_i];
                        let bk = res.books[cls][pass];
                        if bk >= 0 {
                            let book = &books[bk as usize];
                            if !book.vq.is_empty() {
                                let dim = book.dimensions;
                                let mut off = res.begin + part_i * res.partition_size;
                                let end_off = off + res.partition_size;
                                if res.kind == 0 {
                                    let step = res.partition_size / dim.max(1);
                                    for s in 0..step {
                                        let entry = book.decode_scalar(br)?;
                                        let base = entry * dim;
                                        for d in 0..dim {
                                            let dst = off + s + d * step;
                                            if dst < n_spec {
                                                ch_vecs[ch][dst] += book.vq[base + d];
                                            }
                                        }
                                    }
                                } else {
                                    while off < end_off {
                                        let entry = book.decode_scalar(br)?;
                                        let base = entry * dim;
                                        for d in 0..dim {
                                            if off + d < n_spec {
                                                ch_vecs[ch][off + d] += book.vq[base + d];
                                            }
                                        }
                                        off += dim;
                                    }
                                }
                            }
                        }
                    }
                }
                part_i += 1;
            }
            word_i += 1;
            let _ = num_part_words;
        }
    }
    Ok(())
}

/// Exact power-of-two radix-2 complex FFT helper for fast `O(N log N)` IMDCT.
fn fft_complex(re: &mut [f64], im: &mut [f64], inverse: bool) {
    let n = re.len();
    if n <= 1 {
        return;
    }
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while (j & bit) != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let sign = if inverse { 1.0 } else { -1.0 };
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let ang = sign * (2.0 * std::f64::consts::PI / (len as f64));
        let (ws, wc) = ang.sin_cos();
        for start in (0..n).step_by(len) {
            let mut wr = 1.0f64;
            let mut wi = 0.0f64;
            for k in 0..half {
                let u_r = re[start + k];
                let u_i = im[start + k];
                let t_r = wr * re[start + k + half] - wi * im[start + k + half];
                let t_i = wr * im[start + k + half] + wi * re[start + k + half];
                re[start + k] = u_r + t_r;
                im[start + k] = u_i + t_i;
                re[start + k + half] = u_r - t_r;
                im[start + k + half] = u_i - t_i;
                let nwr = wr * wc - wi * ws;
                wi = wr * ws + wi * wc;
                wr = nwr;
            }
        }
        len <<= 1;
    }
}

/// Vorbis I exact IMDCT for power-of-two `n` (`64..=8192`) in `O(N log N)`.
pub(crate) fn vorbis_imdct(spec: &[f32], out: &mut [f32], n: usize) {
    let n2 = n / 2;
    if n < 8 || !n.is_power_of_two() || spec.len() < n2 || out.len() < n {
        return;
    }
    let base_ang = std::f64::consts::PI / (2.0 * n as f64);
    let mut fr = vec![0.0f64; n];
    let mut fi = vec![0.0f64; n];
    for k in 0..n2 {
        let phi = base_ang * ((1 + n2) as f64) * ((2 * k + 1) as f64);
        let (s, c) = phi.sin_cos();
        let x = spec[k] as f64;
        fr[k] = x * c;
        fi[k] = x * s;
    }
    fft_complex(&mut fr, &mut fi, true);
    for (n_idx, slot) in out.iter_mut().take(n).enumerate() {
        let post_ang = (std::f64::consts::PI * (n_idx as f64)) / (n as f64);
        let (ps, pc) = post_ang.sin_cos();
        *slot = (fr[n_idx] * pc - fi[n_idx] * ps) as f32;
    }
}

fn vorbis_slope_window(i: usize, left_n: usize, right_n: usize, n: usize) -> f32 {
    let n2 = n / 2;
    if i < n2 {
        let start = n2 - left_n / 2;
        if i < start {
            0.0
        } else {
            let x = (i - start) as f64 + 0.5;
            let s = ((x / (left_n as f64 * 0.5)) * (std::f64::consts::PI * 0.5)).sin();
            ((std::f64::consts::PI * 0.5) * s * s).sin() as f32
        }
    } else {
        let end = n2 + right_n / 2;
        if i >= end {
            0.0
        } else {
            let x = (i - n2) as f64 + 0.5;
            let s = ((x / (right_n as f64 * 0.5)) * (std::f64::consts::PI * 0.5) + (std::f64::consts::PI * 0.5)).sin();
            ((std::f64::consts::PI * 0.5) * s * s).sin() as f32
        }
    }
}

fn collect_ogg_packets(data: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    if data.len() < 27 || &data[0..4] != b"OggS" {
        return Err(err_corrupt("Invalid Ogg capture pattern (expected 'OggS')"));
    }
    let mut cur = 0usize;
    let mut packets = Vec::new();
    let mut pending = Vec::new();
    let mut target_serial: Option<u32> = None;

    while cur + 27 <= data.len() {
        if &data[cur..cur + 4] != b"OggS" {
            break;
        }
        let version = data[cur + 4];
        if version != 0 {
            return Err(err_corrupt("Unsupported Ogg page version"));
        }
        let header_type = data[cur + 5];
        let serial = u32::from_le_bytes([data[cur + 14], data[cur + 15], data[cur + 16], data[cur + 17]]);
        let num_segs = data[cur + 26] as usize;
        let seg_off = cur + 27;
        if seg_off + num_segs > data.len() {
            return Err(err_corrupt("Ogg segment table truncated"));
        }
        let lacing = &data[seg_off..seg_off + num_segs];
        let payload_len: usize = lacing.iter().map(|&x| x as usize).sum();
        let payload_off = seg_off + num_segs;
        if payload_off + payload_len > data.len() {
            return Err(err_corrupt("Ogg page payload truncated"));
        }

        if target_serial.is_none() {
            target_serial = Some(serial);
        }
        if Some(serial) == target_serial {
            if (header_type & 0x01) == 0 && !pending.is_empty() {
                packets.push(std::mem::take(&mut pending));
            }
            let mut p_cur = payload_off;
            for &seg_len in lacing {
                let sl = seg_len as usize;
                if pending.len().saturating_add(sl) > MAX_OGG_PACKET_BYTES {
                    return Err(err_limit("Ogg packet exceeds 8 MiB limit"));
                }
                pending.extend_from_slice(&data[p_cur..p_cur + sl]);
                p_cur += sl;
                if seg_len < 255 {
                    packets.push(std::mem::take(&mut pending));
                }
            }
        }
        cur = payload_off + payload_len;
    }
    if !pending.is_empty() {
        packets.push(pending);
    }
    Ok(packets)
}

pub fn decode_ogg_to_stereo(
    data: &[u8],
    max_frames: usize,
    deadline: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<(Vec<f32>, u32), String> {
    let packets = collect_ogg_packets(data)?;
    if packets.len() < 3 {
        return Err(err_corrupt("Ogg stream missing 3 Vorbis header packets"));
    }

    // Packet 0: Identification header
    let id = &packets[0];
    if id.len() < 30 || id[0] != 1 || &id[1..7] != b"vorbis" {
        return Err(err_unsupported("Ogg stream is not Vorbis I"));
    }
    let version = u32::from_le_bytes([id[7], id[8], id[9], id[10]]);
    if version != 0 {
        return Err(err_corrupt("Unsupported Vorbis version"));
    }
    let channels = id[11] as usize;
    let sample_rate = u32::from_le_bytes([id[12], id[13], id[14], id[15]]);
    let bs_byte = id[28];
    let blocksize_0 = 1usize << (bs_byte & 0x0F);
    let blocksize_1 = 1usize << ((bs_byte >> 4) & 0x0F);
    if !(1..=8).contains(&channels)
        || sample_rate == 0
        || sample_rate > 192_000
        || blocksize_0 < 64
        || blocksize_1 < blocksize_0
        || blocksize_1 > 8192
    {
        return Err(err_corrupt("Vorbis invalid identification parameters"));
    }

    // Packet 1: Comment header
    if packets[1].len() < 7 || packets[1][0] != 3 || &packets[1][1..7] != b"vorbis" {
        return Err(err_corrupt("Vorbis invalid comment header"));
    }

    // Packet 2: Setup header
    let setup = &packets[2];
    if setup.len() < 7 || setup[0] != 5 || &setup[1..7] != b"vorbis" {
        return Err(err_corrupt("Vorbis invalid setup header"));
    }
    let mut br = LsbBits::new(&setup[7..]);
    let nb_books = br.read_bits(8)? as usize + 1;
    if nb_books > MAX_VORBIS_CODEBOOKS {
        return Err(err_limit("Vorbis codebook count exceeds limit"));
    }
    let mut books = Vec::with_capacity(nb_books);
    for _ in 0..nb_books {
        books.push(parse_codebook(&mut br)?);
    }

    let time_count = br.read_bits(6)? as usize + 1;
    for _ in 0..time_count {
        if br.read_bits(16)? != 0 {
            return Err(err_corrupt("Vorbis non-zero time transform"));
        }
    }

    let floor_count = br.read_bits(6)? as usize + 1;
    if floor_count > MAX_VORBIS_FLOORS {
        return Err(err_limit("Vorbis floor count exceeds limit"));
    }
    let mut floors = Vec::with_capacity(floor_count);
    for _ in 0..floor_count {
        let ft = br.read_bits(16)?;
        if ft != 1 {
            return Err(err_unsupported("Vorbis floor0 is not supported (requires floor1)"));
        }
        floors.push(parse_floor1(&mut br, nb_books)?);
    }

    let res_count = br.read_bits(6)? as usize + 1;
    if res_count > MAX_VORBIS_RESIDUES {
        return Err(err_limit("Vorbis residue count exceeds limit"));
    }
    let mut residues = Vec::with_capacity(res_count);
    for _ in 0..res_count {
        let rk = br.read_bits(16)? as u16;
        if rk > 2 {
            return Err(err_corrupt("Vorbis invalid residue type > 2"));
        }
        residues.push(parse_residue(&mut br, rk, nb_books)?);
    }

    let map_count = br.read_bits(6)? as usize + 1;
    if map_count > MAX_VORBIS_MAPPINGS {
        return Err(err_limit("Vorbis mapping count exceeds limit"));
    }
    let mut mappings = Vec::with_capacity(map_count);
    for _ in 0..map_count {
        if br.read_bits(16)? != 0 {
            return Err(err_corrupt("Vorbis unsupported mapping type"));
        }
        let submaps = if br.read_flag()? { br.read_bits(4)? as usize + 1 } else { 1 };
        let mut coupling_mag = Vec::new();
        let mut coupling_ang = Vec::new();
        if br.read_flag()? {
            let steps = br.read_bits(8)? as usize + 1;
            let ch_bits = ilog((channels - 1) as u32);
            for _ in 0..steps {
                let m = br.read_bits(ch_bits)? as usize;
                let a = br.read_bits(ch_bits)? as usize;
                if m >= channels || a >= channels || m == a {
                    return Err(err_corrupt("Vorbis invalid channel coupling indices"));
                }
                coupling_mag.push(m);
                coupling_ang.push(a);
            }
        }
        if br.read_bits(2)? != 0 {
            return Err(err_corrupt("Vorbis non-zero mapping reserved bits"));
        }
        let mut mux = vec![0usize; channels];
        if submaps > 1 {
            for m in &mut mux {
                let v = br.read_bits(4)? as usize;
                if v >= submaps {
                    return Err(err_corrupt("Vorbis mapping mux out of range"));
                }
                *m = v;
            }
        }
        let mut floor_idx = Vec::with_capacity(submaps);
        let mut residue_idx = Vec::with_capacity(submaps);
        for _ in 0..submaps {
            let _ = br.read_bits(8)?;
            let fi = br.read_bits(8)? as usize;
            let ri = br.read_bits(8)? as usize;
            if fi >= floor_count || ri >= res_count {
                return Err(err_corrupt("Vorbis mapping floor/residue index out of range"));
            }
            floor_idx.push(fi);
            residue_idx.push(ri);
        }
        mappings.push(MappingCfg {
            submaps,
            coupling_mag,
            coupling_ang,
            mux,
            floor_idx,
            residue_idx,
        });
    }

    let mode_count = br.read_bits(6)? as usize + 1;
    if mode_count > MAX_VORBIS_MODES {
        return Err(err_limit("Vorbis mode count exceeds limit"));
    }
    let mut modes = Vec::with_capacity(mode_count);
    for _ in 0..mode_count {
        let blockflag = br.read_flag()?;
        let wt = br.read_bits(16)?;
        let tt = br.read_bits(16)?;
        let mapping = br.read_bits(8)? as usize;
        if wt != 0 || tt != 0 || mapping >= map_count {
            return Err(err_corrupt("Vorbis invalid mode entry"));
        }
        modes.push(ModeCfg { blockflag, mapping });
    }
    if !br.read_flag()? {
        return Err(err_corrupt("Vorbis setup framing bit missing"));
    }

    // Audio packet decoding
    let mode_bits = ilog((mode_count - 1) as u32);
    let mut prev_window: Option<(Vec<Vec<f32>>, usize)> = None;
    let mut out_stereo = Vec::new();
    let mut ch_spec = vec![vec![0.0f32; blocksize_1 / 2]; channels];
    let mut ch_floor = vec![vec![0.0f32; blocksize_1 / 2]; channels];
    let mut pcm_work = vec![vec![0.0f32; blocksize_1]; channels];

    for (pkt_idx, pkt) in packets[3..].iter().enumerate() {
        check_deadline(deadline)?;
        let _ = pkt_idx;
        if pkt.is_empty() {
            continue;
        }
        let mut pbr = LsbBits::new(pkt);
        if pbr.read_flag()? {
            continue; // skip non-audio packet
        }
        let mode_idx = pbr.read_bits(mode_bits)? as usize;
        if mode_idx >= mode_count {
            return Err(err_corrupt("Vorbis packet mode index out of range"));
        }
        let mode = modes[mode_idx];
        let n = if mode.blockflag { blocksize_1 } else { blocksize_0 };
        let n2 = n / 2;
        let (prev_flag, next_flag) = if mode.blockflag {
            (pbr.read_flag()?, pbr.read_flag()?)
        } else {
            (false, false)
        };
        let map = &mappings[mode.mapping];

        let mut nonzero = vec![false; channels];
        for ch in 0..channels {
            let sm = map.mux[ch];
            let fl = &floors[map.floor_idx[sm]];
            let has_floor = decode_floor1_packet(&mut pbr, fl, &books, n2, &mut ch_floor[ch][..n2])?;
            nonzero[ch] = has_floor;
            for v in ch_spec[ch][..n2].iter_mut() {
                *v = 0.0;
            }
        }

        // Propagate coupled channels zero flags per Vorbis I spec
        for i in 0..map.coupling_mag.len() {
            if nonzero[map.coupling_mag[i]] || nonzero[map.coupling_ang[i]] {
                nonzero[map.coupling_mag[i]] = true;
                nonzero[map.coupling_ang[i]] = true;
            }
        }

        // Residue decode per submap
        for sm in 0..map.submaps {
            let res = &residues[map.residue_idx[sm]];
            let mut sm_channels: Vec<usize> = Vec::new();
            let mut do_not_decode = vec![false; channels];
            for ch in 0..channels {
                if map.mux[ch] == sm {
                    do_not_decode[sm_channels.len()] = !nonzero[ch];
                    sm_channels.push(ch);
                }
            }
            if sm_channels.is_empty() || sm_channels.iter().all(|&c| !nonzero[c]) {
                continue;
            }
            let _ = do_not_decode;
            // Collect owned slices safely via split/temp buffers to pass `&mut [&mut [f32]]`
            let mut temp_vecs: Vec<Vec<f32>> = vec![vec![0.0f32; n2]; sm_channels.len()];
            {
                let mut refs: Vec<&mut [f32]> = temp_vecs.iter_mut().map(|v| v.as_mut_slice()).collect();
                decode_residue_vectors(&mut pbr, res, &books, &mut refs, n2)?;
            }
            for (local_i, &ch) in sm_channels.iter().enumerate() {
                if nonzero[ch] {
                    ch_spec[ch][..n2].copy_from_slice(&temp_vecs[local_i]);
                }
            }
        }

        // Inverse channel coupling
        for i in (0..map.coupling_mag.len()).rev() {
            let mc = map.coupling_mag[i];
            let ac = map.coupling_ang[i];
            for k in 0..n2 {
                let m = ch_spec[mc][k];
                let a = ch_spec[ac][k];
                let (nm, na) = if m > 0.0 {
                    if a > 0.0 { (m, m - a) } else { (m + a, m) }
                } else if a > 0.0 {
                    (m, m + a)
                } else {
                    (m - a, m)
                };
                ch_spec[mc][k] = nm;
                ch_spec[ac][k] = na;
            }
        }

        // Dot floor * residue & IMDCT & window
        let left_w = if mode.blockflag && !prev_flag { blocksize_0 } else { n };
        let right_w = if mode.blockflag && !next_flag { blocksize_0 } else { n };
        for ch in 0..channels {
            if nonzero[ch] {
                for k in 0..n2 {
                    ch_spec[ch][k] *= ch_floor[ch][k];
                }
                vorbis_imdct(&ch_spec[ch][..n2], &mut pcm_work[ch][..n], n);
                for (idx, s) in pcm_work[ch][..n].iter_mut().enumerate() {
                    *s *= vorbis_slope_window(idx, left_w, right_w, n);
                }
            } else {
                for s in pcm_work[ch][..n].iter_mut() {
                    *s = 0.0;
                }
            }
        }

        if let Some((prev_pcm, prev_n)) = prev_window.take() {
            let emit_frames = (prev_n + n) / 4;
            if (out_stereo.len() / 2).saturating_add(emit_frames) > max_frames {
                return Err(err_limit("Ogg decoded PCM exceeds 64 MiB safety limit"));
            }
            let prev_half = prev_n / 2;
            let cur_half = n / 2;
            let overlap = prev_half.min(cur_half);
            // Actually Vorbis overlap-add alignment centers on midpoint:
            let prev_start = if prev_n > n { (prev_n - n) / 4 } else { 0 };
            let cur_start = if n > prev_n { (n - prev_n) / 4 } else { 0 };
            let _ = (emit_frames, prev_start, cur_start);
            for i in 0..overlap {
                let l = prev_pcm[0][prev_half + i] + pcm_work[0][i];
                let r = if channels >= 2 {
                    prev_pcm[1][prev_half + i] + pcm_work[1][i]
                } else {
                    l
                };
                out_stereo.push(l);
                out_stereo.push(r);
            }
        }
        let saved: Vec<Vec<f32>> = pcm_work.iter().map(|v| v[..n].to_vec()).collect();
        prev_window = Some((saved, n));
    }

    if out_stereo.is_empty() {
        return Err(err_corrupt("Ogg Vorbis stream yielded no audio frames"));
    }
    Ok((out_stereo, sample_rate))
}
