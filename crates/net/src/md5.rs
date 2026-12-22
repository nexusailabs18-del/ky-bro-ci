//! In-tree MD5 (RFC 1321) — the hash HTTP `Digest` proxy authentication needs.
//!
//! Why in-tree: `md5`/`md-5` is NOT in the workspace `Cargo.lock`, and the
//! vendored BoringSSL shim (`third_party/boringssl`) exports neither `MD5()`
//! nor `MD5_Init` through its Rust API, so there is nothing to call. Pulling a
//! crate over the ≤120-crate ceiling (§11.2) for one 64-step compression
//! function is not worth it, and MD5 here is not a security primitive: it is
//! the challenge/response hash RFC 2617 (still what essentially every proxy
//! that is not NTLM/Kerberos speaks) mandates, and breaking it is not an
//! attack on anything this engine protects.
//!
//! Only what Digest needs is implemented: the compression function plus the
//! RFC's padding and 64-bit length finalisation. No incremental/hmac API.

/// MD5 digest of `data` (16 bytes, little-endian word order).
pub fn md5(data: &[u8]) -> [u8; 16] {
    // RFC 1321 §3.3 initial values.
    let mut a: u32 = 0x6745_2301;
    let mut b: u32 = 0xefcd_ab89;
    let mut c: u32 = 0x98ba_dcfe;
    let mut d: u32 = 0x1032_5476;

    // §3.1/§3.2: append 0x80, zero-pad to 56 mod 64, then the bit length.
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    for block in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let j = i * 4;
            *word = u32::from_le_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        let (mut aa, mut bb, mut cc, mut dd) = (a, b, c, d);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((bb & cc) | (!bb & dd), i),
                16..=31 => ((dd & bb) | (!dd & cc), (5 * i + 1) % 16),
                32..=47 => (bb ^ cc ^ dd, (3 * i + 5) % 16),
                _ => (cc ^ (bb | !dd), (7 * i) % 16),
            };
            let f = f.wrapping_add(aa).wrapping_add(k(i)).wrapping_add(m[g]);
            aa = dd;
            dd = cc;
            cc = bb;
            bb = bb.wrapping_add(f.rotate_left(S[i]));
        }
        a = a.wrapping_add(aa);
        b = b.wrapping_add(bb);
        c = c.wrapping_add(cc);
        d = d.wrapping_add(dd);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a.to_le_bytes());
    out[4..8].copy_from_slice(&b.to_le_bytes());
    out[8..12].copy_from_slice(&c.to_le_bytes());
    out[12..16].copy_from_slice(&d.to_le_bytes());
    out
}

/// Lowercase hex of [`md5`] — the form RFC 2617 hashes are compared in.
pub fn md5_hex(data: &[u8]) -> String {
    hex_encode(&md5(data))
}

/// Lowercase hex of arbitrary bytes (two chars per byte, no separators).
///
/// Used for the RFC 2617 hash strings and for the proxy client nonce, which
/// is half a SHA-256 digest rendered as hex.
pub fn hex_encode(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(data.len() * 2);
    for byte in data {
        s.push(HEX[(byte >> 4) as usize] as char);
        s.push(HEX[(byte & 0x0f) as usize] as char);
    }
    s
}

/// Per-round left-rotate amounts (RFC 1321 §3.4).
#[rustfmt::skip]
const S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
    5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20,
    4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
    6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

/// `T[i] = floor(abs(sin(i + 1)) * 2^32)` (RFC 1321 §3.4).
///
/// Computed rather than tabulated: 64 `f64::sin` calls per digest is noise
/// next to the rest of the round function, and it keeps the RFC's definition
/// (instead of a hand-transcribed table that can silently drift) as the source
/// of truth. IEEE-754 doubles reproduce the published constants exactly.
fn k(i: usize) -> u32 {
    let x = (i as f64 + 1.0).sin().abs() * 4_294_967_296.0;
    x as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            md5_hex(b"abcdefghijklmnopqrstuvwxyz"),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
        assert_eq!(
            md5_hex(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"),
            "d174ab98d277d9f5a5611c2c9f419d9f"
        );
    }

    /// The padding boundaries: 55/56/57-byte inputs exercise the extra block.
    #[test]
    fn padding_boundaries() {
        assert_eq!(md5_hex(&[b'a'; 55]), "ef1772b6dff9a122358552954ad0df65");
        assert_eq!(md5_hex(&[b'a'; 56]), "3b0c8ac703f828b04c6c197006d17218");
        // 64 bytes of 'a' is the classic second-block case.
        assert_eq!(md5_hex(&[b'a'; 64]), "014842d480b571495a4a0363793f7367");
    }

    #[test]
    fn k_table_matches_rfc() {
        assert_eq!(k(0), 0xd76a_a478);
        assert_eq!(k(1), 0xe8c7_b756);
        assert_eq!(k(31), 0x8d2a_4c8a);
        assert_eq!(k(63), 0xeb86_d391);
    }

    #[test]
    fn digest_is_16_bytes_little_endian_words() {
        let d = md5(b"abc");
        assert_eq!(d.len(), 16);
        // "abc" digests to 900150983cd24fb0d6963f7d28e17f72, so the first word
        // on the wire is 0x98_50_01_90 — little-endian, per RFC 1321 §3.5.
        assert_eq!(&d[0..4], &[0x90, 0x01, 0x50, 0x98]);
        assert_eq!(&d[4..8], &[0x3c, 0xd2, 0x4f, 0xb0]);
    }
}
