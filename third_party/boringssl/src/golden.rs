//! The pinned Chrome-for-Testing reference ClientHello.
//!
//! The bytes are a ClientHello captured from `Google Chrome for Testing
//! 131.0.6778.33` (`--headless=new`, navigating to `https://127.0.0.1:9443/`)
//! by a raw TCP listener that sniffs the plaintext handshake before any TLS
//! parsing; the handshake message is stored here with the record header
//! stripped.
//!
//! **W778A — the W769A "correction" was wrong and has been reverted.** W769A
//! rewrote the ALPS (`application_settings`) codepoint in this capture from the
//! captured `0x44cd` (17613) to `0x4469` (17513), on the strength of a W767A
//! capture. Three later measurements contradict that: W773A saw `0x44cd` on
//! 12/12 Chrome-for-Testing 131.0.6778.204 connections, W776A on 72/72, and
//! W778A — asking that same Chrome to load `https://tls.peet.ws/api/all` — got
//! `application_settings (17613)` echoed back together with
//! `ja4 = t13d1516h2_8daaf6152771_d8a2da3f94cd`, which is exactly the JA4 our
//! own engine produces when it sends 17613. The fixture bytes and the JA3/JA4
//! constants below are therefore the *original* capture data again, and our
//! engine emits 17613 on TCP and QUIC ([`crate::ALPS_CODEPOINT`]).
//!
//! Note that JA4 does not exclude ALPS from its extension hash (peet's `ja4_r`
//! lists `44cd` verbatim), so the codepoint is part of the fingerprint: the
//! 17513 set hashes to `02713d6af862`, Chrome 131's 17613 set to
//! `d8a2da3f94cd`.
//!
//! This module is the single source of truth for the reference: the golden
//! regression test (`tests/chrome131_golden.rs`) and the live diff tooling
//! (`crates/net/examples/hello_capture.rs`) both read the bytes from here, so
//! the fixture can never drift between them.

use crate::clienthello::ClientHello;

/// Chrome 131 ClientHello, handshake message bytes (record header stripped).
pub const CHROME_131_CLIENT_HELLO_HEX: &str = concat!(
    "010006bc03031bbdf3c6e410d09f3ea53f8a053eae381fd77f9cd84a308edbe6",
    "158c60f7a73b20f72b7c1b433daf3a41b68bf095a19d8658b2f86d7f775b6150",
    "35e2aa66ccab4f00204a4a130113021303c02bc02fc02cc030cca9cca8c013c0",
    "14009c009d002f003501000653eaea000044cd00050003026832fe0d00da0000",
    "0100011900200125d49da4b190d467b227620103d5dc41b922358ef5715e4e2f",
    "618e4c51905b00b0039d57e463e2b01a9f91aa3db7b9a25bf25ab2b32cc24300",
    "700e6fc04b63c2c1e953c5617a341fd00c19914ffedd739040da6b5d6749bd22",
    "b7ebf73d93ed756c896ad842f5204076b79550f3444f9e5177e88e3c30c41353",
    "e2b57fff70632b13d4c734f677326a5d46b314a5065300d60c18a112e7e00f72",
    "124430f742de29ba66266654babb8dd9cf6b5fe36822fc6404373e989fe36280",
    "67977c836d03abe6057be5c541001da93751c324eee12499002d000201010023",
    "0000000d00120010040308040401050308050501080606010010000e000c0268",
    "3208687474702f312e31ff01000100001b0003020002002b0007063a3a030403",
    "0300120000000b00020100000500050100000000000a000c000a4a4a11ec001d",
    "00170018003304ef04ed4a4a00010011ec04c06d7c0d92cc3d2907208f3779bf",
    "f4ba2236a5a3f07b3ff40a6f292bc8753f10092b48207c8d5b8a292c01db414d",
    "8442179750037e77297f154d2d70c6771c68592a94fb225da9d63525aa8382a4",
    "31da4c162eb14ad689c9ddc86b39c35e290a899b3141643c5e2f356ecf8ac211",
    "f92dd9429fac84947f6179bbf410cda7b54237b0a9891a8be2a1675b3becb82e",
    "8af62d71c43048f5617488541f491abc441a20f4cff6760c40849a213aa1faeb",
    "396c2baba18c91def0b14dd13ea4b837bce0cd8af8a310740a2eb634d29bcade",
    "68096d3442dddacdbcc6700bb348ae6982da469bcbbb6469c74ea981b2e2463a",
    "66a46aafa8bc133675b2c72b6483b804b55d0ed8a630798abf3cc6f8825fc9cb",
    "57155c6ccffc2e2843911c2a89fc192459cc8d9972567dc2ab04d521c0a7123c",
    "0a753b7809c4b96fad9b1fac18b2873681f76958606501c1f683c05318b9d21f",
    "c2f8a336d220be5848bba908a0246b815ace94494d76f87117b39a04b26f0320",
    "89f203b58c1b78a062ba19d214fb722400fcbd0b9c3420b285e6276b8701c7f9",
    "7a4304916a40a73e3a1c99e8a34c3a96cd05915ac3a51500c60aa190ab3b240e",
    "cee5c4f93b19c5fc88c63b023a6487c3d238e44c4d28e648f095cdb7f6bca885",
    "344515aaf1e04348b3a561cc16af2cb25b7c5af02c54c6f14e9da537014429c8",
    "bca25c04a6f543110fd84b6df11fcf1b5712766b00f7c248379b00a456c6a842",
    "7fb4052c27c787e2a9671c0835c4cb7d387c3c955eaae25a4ccc780ae0ccb744",
    "b74e5c6634b0902391929cba3801e7739935a4f1a564c9423f07b324ccd9144c",
    "ca146b9caeb6b560afb1ce02a35182a3c05c8929f7387380b6a618d92f7c51be",
    "108499eb37cf756421acb0a5a291b4bba395b4a8c6cc435089318bcbe93c1cdc",
    "635930816ee1a726c6301b83c85bf918a1672181880674156df7c661887bcc60",
    "f5ab59e18199aa53628ac40fac5d439467542c1a626ac40f3bca07484ebb4714",
    "1a039b09ec0e68f82b3ca15df93799543315e3929fe833c5db196b283b198474",
    "bc4b48aa9bc45475545fe55abcb98885ccfc6397a922fcf94c900c4e5c80214e",
    "3477d79c1808709d91417f27377f791319ced313a5dc7db74a2fb47421a420b6",
    "7bab2b2b67b7a870b2eef0be0d2cabbae0c678a256a7179dde5bc755db0300c0",
    "b3cae85ba6344c2d1740b8c6a5c55a6452392bc2029e97865070d49574831ea8",
    "f3890eb94d723781d3ca9677802b6a207263588598d32138fa1b3134b7d1367d",
    "994221dd2487e13123ab042169939f37c4214185b00b2b9877aa979bb166687b",
    "62432b8937f8c4c13c6cf84c84a5702ab98c8d0f3b0eb6e49cb5109822911eb9",
    "0914ee840d7e2a596d992c437bc74a2a8f3d2326a272c569d594fed132239a82",
    "e0846611c587efd54afbb22feb4762ef57b8cec890a937033a391aee635e2ff3",
    "497e728bf8f5b29bb4282ef6332ce04bc529be5a2c51f3d04978f3a7d1c8b96d",
    "61231a36bdaa036a7297531234110909857de9b72513336e9263f65597d15187",
    "3af8171ba804bbd3c7c7631c82a30ba8f3acdfd998a5b2c31521c27178c4bb4c",
    "08cf40a8140c9513267964cb07b9b81a79d6501a9ae4eda62cdac9b21195b099",
    "b6c5d876c2a844472fa6334d508e46f114d0cd68231fe6146200dffabcf55ab6",
    "9228a5f044abe9e1349a0a6ec7fba3db99d117001d0020ba4bd58744fc5fab94",
    "55c41195033c2b67837cfa4a7972455da0f28a06c06665001700004a4a000100",
);

/// JA3 canonical string (GREASE stripped) of the reference capture.
pub const CHROME_131_JA3_STRING: &str =
    "771,4865-4866-4867-49195-49199-49196-49200-52393-52392-49171-49172-156-157-47-53,\
     17613-65037-45-35-13-16-65281-27-43-18-11-5-10-51-23,4588-29-23-24,0";

/// JA3 md5 of the reference capture (Salesforce/FoxIO reference
/// implementation).
pub const CHROME_131_JA3_MD5: &str = "ed5c2795cd0c4ed178e067a86faa766d";

/// JA4 of the reference capture (FoxIO reference implementation). Note `i` —
/// the capture connected to a bare IP literal, so no SNI was sent.
pub const CHROME_131_JA4: &str = "t13i1515h2_8daaf6152771_d8a2da3f94cd";

/// Same persona with SNI present: `server_name` is counted (extension count
/// 15 -> 16) but not hashed, so only the prefix changes.
pub const CHROME_131_JA4_WITH_SNI: &str = "t13d1516h2_8daaf6152771_d8a2da3f94cd";

/// Parses the reference capture into a [`ClientHello`].
pub fn chrome131_golden_hello() -> ClientHello {
    let bytes = hex_decode(CHROME_131_CLIENT_HELLO_HEX);
    ClientHello::parse(&bytes).expect("Chrome 131 golden fixture must parse")
}

/// Raw handshake-message bytes of the reference capture.
pub fn chrome131_golden_bytes() -> Vec<u8> {
    hex_decode(CHROME_131_CLIENT_HELLO_HEX)
}

/// Lowercase-hex decoder (test/tooling helper).
pub fn hex_decode(hex: &str) -> Vec<u8> {
    let hex: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex"))
        .collect()
}

/// Lowercase-hex encoder (tooling helper).
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}
