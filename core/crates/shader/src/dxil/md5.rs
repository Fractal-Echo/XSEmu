//! MD5 (RFC 1321), for the `HASH` part: the shader hash the runtime and tools key on is the MD5 of the module's
//! bitcode. And the DXIL validator's variant of it, which signs a container for the runtime.

const S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4,
    11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const INIT: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];

pub fn md5(data: &[u8]) -> [u8; 16] {
    let mut h = INIT;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        compress(&mut h, chunk);
    }
    digest(h)
}

/// The DXIL validator's container hash, which the D3D12 runtime checks before it passes DXIL on: MD5's rounds with
/// the message's bit length moved to the first dword of the last block and `2 * length + 1` in its last, so no MD5
/// digest collides with one. Computed over the container from its version field (byte 20) to its end. The algorithm
/// is DXC's `ComputeHashRetail` (lib/DxilHash/DxilHash.cpp, University of Illinois/NCSA licence), which Microsoft
/// published for tools that write DXIL without the validator; written here from that description.
pub fn validator_hash(data: &[u8]) -> [u8; 16] {
    let mut h = INIT;
    let (blocks, rest) = data.as_chunks::<64>();
    for chunk in blocks {
        compress(&mut h, chunk);
    }
    let bits = (data.len() as u32).wrapping_mul(8).to_le_bytes();
    let tail = ((data.len() as u32).wrapping_mul(2) | 1).to_le_bytes();
    let mut last = [0u8; 64];
    if rest.len() < 56 {
        last[..4].copy_from_slice(&bits);
        last[4..4 + rest.len()].copy_from_slice(rest);
        last[4 + rest.len()] = 0x80;
    } else {
        let mut first = [0u8; 64];
        first[..rest.len()].copy_from_slice(rest);
        first[rest.len()] = 0x80;
        compress(&mut h, &first);
        last[..4].copy_from_slice(&bits);
    }
    last[60..].copy_from_slice(&tail);
    compress(&mut h, &last);
    digest(h)
}

fn compress(h: &mut [u32; 4], chunk: &[u8; 64]) {
    let k: [u32; 64] = std::array::from_fn(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32);
    let m: [u32; 16] = std::array::from_fn(|i| u32::from_le_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]));
    let [mut a, mut b, mut c, mut d] = *h;
    for i in 0..64 {
        let (f, g) = match i / 16 {
            0 => ((b & c) | (!b & d), i),
            1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
            2 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };
        let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
        a = d;
        d = c;
        c = b;
        b = b.wrapping_add(f.rotate_left(S[i]));
    }
    for (x, y) in h.iter_mut().zip([a, b, c, d]) {
        *x = x.wrapping_add(y);
    }
}

fn digest(h: [u32; 4]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, w) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{md5, validator_hash};

    fn hex(b: [u8; 16]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn rfc_1321_vectors() {
        assert_eq!(hex(md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            hex(md5(b"12345678901234567890123456789012345678901234567890123456789012345678901234567890")),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
    }

    /// Digests of `i * 7 + 3` byte patterns from DXC's own `ComputeHashRetail`, at every length its padding treats
    /// differently: none, a partial block with room for the length, without it, and whole blocks.
    #[test]
    fn validator_hash_matches_dxc() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        let vectors = [
            (0, "140d60f6b775e2ba4e4abed401b2e9a1"),
            (1, "06f94cb281d1981af4f9a91b370ae308"),
            (55, "9ab63592763f16cbf9faadc10871b3dc"),
            (56, "9631e575809c7fec27e1a79c6dbf0704"),
            (63, "69c87038086b06ae036a445580d52800"),
            (64, "702b2563302d9691eda44cda5fef4b68"),
            (119, "953cfe1c495908c5129cd5a6ae089ecd"),
            (120, "71f04dacbba086d5aef734027044308c"),
            (1000, "ee26551cff5fe1584a352e8d6bba6a77"),
        ];
        for (len, want) in vectors {
            assert_eq!(hex(validator_hash(&data[..len])), want, "{len} bytes");
        }
    }
}
