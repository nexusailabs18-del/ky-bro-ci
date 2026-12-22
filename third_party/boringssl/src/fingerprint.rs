//! JA3 / JA4 fingerprint computation for a captured ClientHello.
//!
//! References:
//! * JA3 — Salesforce, BSD-3: md5 of
//!   `SSLVersion,Ciphers,Extensions,EllipticCurves,ECPointFormats`.
//! * JA4 — FoxIO, BSD-3: `t<ver><sni><#cipher><#ext><alpn>_<cipherhash>_<exthash>`,
//!   where both hashes are the first 12 hex chars of the SHA-256 of the
//!   **sorted**, GREASE-stripped, comma-joined lists. JA4 additionally drops
//!   `server_name` (0x0000) and ALPN (0x0010) from the extension hash and
//!   appends the signature-algorithm list to it.
//!
//! MD5 is implemented inline (the workspace has no md5 dependency and the
//! dependency ceiling is a hard constraint); SHA-256 comes from `sha2`.

use crate::clienthello::ClientHello;
use crate::is_grease;

/// Computes the JA3 canonical string and its md5 hex digest.
///
/// GREASE values are stripped from every list, matching the reference
/// implementations. The version field is the ClientHello's `client_version`
/// (771 for a TLS 1.2-era hello).
pub fn ja3(hello: &ClientHello) -> (String, String) {
    let ciphers: Vec<String> = hello
        .cipher_suites
        .iter()
        .copied()
        .filter(|c| !is_grease(*c))
        .map(|c| c.to_string())
        .collect();
    let extensions: Vec<String> = hello
        .extensions
        .iter()
        .map(|e| e.ext_type)
        .filter(|e| !is_grease(*e))
        .map(|e| e.to_string())
        .collect();
    let groups: Vec<String> = hello
        .supported_groups()
        .into_iter()
        .filter(|g| !is_grease(*g))
        .map(|g| g.to_string())
        .collect();
    let points: Vec<String> = hello
        .ec_point_formats()
        .iter()
        .map(|p| p.to_string())
        .collect();

    // Lists are dash-joined, fields comma-joined (Salesforce reference).
    let string = [
        hello.client_version.to_string(),
        ciphers.join("-"),
        extensions.join("-"),
        groups.join("-"),
        points.join("-"),
    ]
    .join(",");
    (string.clone(), md5_hex(string.as_bytes()))
}

/// Computes the JA4 fingerprint (`a_b_c`).
pub fn ja4(hello: &ClientHello) -> String {
    let mut ciphers: Vec<String> = hello
        .cipher_suites
        .iter()
        .copied()
        .filter(|c| !is_grease(*c))
        .map(|c| format!("{c:04x}"))
        .collect();
    ciphers.sort_unstable();

    let extensions: Vec<u16> = hello
        .extensions
        .iter()
        .map(|e| e.ext_type)
        .filter(|e| !is_grease(*e))
        .collect();

    // Signature algorithms are appended in *wire* order (the FoxIO reference
    // only sorts the extension list).
    let sigalgs: Vec<String> = hello
        .signature_algorithms()
        .into_iter()
        .filter(|a| !is_grease(*a))
        .map(|a| format!("{a:04x}"))
        .collect();

    let version = match hello.max_supported_version() {
        Some(0x0304) => "13",
        Some(0x0303) => "12",
        Some(0x0302) => "11",
        Some(0x0301) => "10",
        Some(0x0300) => "s3",
        Some(0x0002) => "s2",
        _ => "00",
    };
    let sni = if hello.server_names().is_empty() {
        "i"
    } else {
        "d"
    };
    let alpn = hello.alpn().first().map_or_else(
        || "00".to_string(),
        |first| {
            let mut chars = first.chars();
            let f = chars.next().unwrap_or('0');
            let l = chars.next_back().unwrap_or(f);
            format!("{f}{l}")
        },
    );

    // server_name (0x0000) and ALPN (0x0010) are counted but not hashed.
    let mut ext_hash_input: Vec<String> = extensions
        .iter()
        .filter(|e| !matches!(**e, 0 | 16))
        .map(|e| format!("{e:04x}"))
        .collect();
    ext_hash_input.sort_unstable();
    let ext_hash_string = format!(
        "{exts}_{sigalgs}",
        exts = ext_hash_input.join(","),
        sigalgs = sigalgs.join(",")
    );

    let cipher_hash = sha256_12(ciphers.join(",").as_bytes());
    let ext_hash = sha256_12(ext_hash_string.as_bytes());

    format!(
        "t{version}{sni}{:02}{:02}{alpn}_{cipher_hash}_{ext_hash}",
        ciphers.len().min(99),
        extensions.len().min(99),
    )
}

/// First 12 hex characters of SHA-256.
fn sha256_12(input: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(input);
    let mut out = String::with_capacity(12);
    for byte in &digest[..6] {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

// ---------------------------------------------------------------------------
// MD5 (RFC 1321) — no external dependency
// ---------------------------------------------------------------------------

/// md5 of `input`, lowercase hex.
pub fn md5_hex(input: &[u8]) -> String {
    let digest = md5(input);
    let mut out = String::with_capacity(32);
    for byte in &digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// md5 of `input`.
pub fn md5(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f
                .wrapping_add(a)
                .wrapping_add(K[i])
                .wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_rfc1321_vectors() {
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
    }

    #[test]
    fn sha256_12_matches_reference() {
        assert_eq!(sha256_12(b""), "e3b0c44298fc");
        assert_eq!(sha256_12(b"abc"), "ba7816bf8f01");
    }
}
