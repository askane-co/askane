use crate::modules::build_module;
use crate::value::Value;
use crate::vm::VM;

pub fn module() -> Value {
    build_module(
        "hash",
        &[
            ("sha256", hash_sha256),
            ("crc32", hash_crc32),
            ("fnv1a", hash_fnv1a),
        ],
        &[],
    )
}

const MAX_HASH_INPUT: usize = 32 * 1024 * 1024;

fn sha256_compress(h: &mut [u32; 8], block: &[u8; 64]) {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }
    let next = [a, b, c, d, e, f, g, hh];
    for i in 0..8 {
        h[i] = h[i].wrapping_add(next[i]);
    }
}

pub(crate) fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let full_chunks = data.chunks_exact(64);
    let rem = full_chunks.remainder();
    for chunk in full_chunks {
        let block: &[u8; 64] = chunk.try_into().unwrap();
        sha256_compress(&mut h, block);
    }

    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total_tail_len = if rem.len() < 56 { 64 } else { 128 };
    let bit_len = (data.len() as u64).wrapping_mul(8);
    tail[total_tail_len - 8..total_tail_len].copy_from_slice(&bit_len.to_be_bytes());
    let first: &[u8; 64] = tail[..64].try_into().unwrap();
    sha256_compress(&mut h, first);
    if total_tail_len == 128 {
        let second: &[u8; 64] = tail[64..128].try_into().unwrap();
        sha256_compress(&mut h, second);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hash_sha256(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("hash.sha256() expects 1 argument (bytes, str, or byte list)".to_string());
    }
    let data = args[0].as_bytes_cow("hash.sha256()")?;
    if data.len() > MAX_HASH_INPUT {
        return Err("hash.sha256(): input exceeds 32 MiB limit".to_string());
    }
    vm.charge_work((data.len() as u64) / 32 + 1)?;
    vm.check_timeout()?;
    let digest = sha256_bytes(&data);
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{:02x}", b));
    }
    Ok(Value::from_str(hex))
}

fn hash_crc32(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("hash.crc32() expects 1 argument (bytes, str, or byte list)".to_string());
    }
    let data = args[0].as_bytes_cow("hash.crc32()")?;
    if data.len() > MAX_HASH_INPUT {
        return Err("hash.crc32(): input exceeds 32 MiB limit".to_string());
    }
    vm.charge_work((data.len() as u64) / 64 + 1)?;
    vm.check_timeout()?;
    let mut crc: u32 = 0xFFFF_FFFF;
    for (i, &b) in data.iter().enumerate() {
        if i & 65535 == 0 {
            vm.check_timeout()?;
        }
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    Ok(Value::Int((!crc) as i64))
}

fn hash_fnv1a(vm: &mut VM, args: &[Value]) -> Result<Value, String> {
    if args.len() != 1 {
        return Err("hash.fnv1a() expects 1 argument (bytes, str, or byte list)".to_string());
    }
    let data = args[0].as_bytes_cow("hash.fnv1a()")?;
    if data.len() > MAX_HASH_INPUT {
        return Err("hash.fnv1a(): input exceeds 32 MiB limit".to_string());
    }
    vm.charge_work((data.len() as u64) / 64 + 1)?;
    vm.check_timeout()?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (i, &b) in data.iter().enumerate() {
        if i & 65535 == 0 {
            vm.check_timeout()?;
        }
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    Ok(Value::Int(h as i64))
}
