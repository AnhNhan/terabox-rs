//! The crypto the passport endpoints require. The byte-level construction matches what the
//! server expects.
//!
//! Password material: `md5hex(password)` + its decimal length, RSA PKCS#1 v1.5, base64, then
//! url-safe. `prand`: SHA-1 over the dash-joined challenge fields.

use base64::Engine;
use md5::{Digest, Md5};
use sha1::Sha1;

use crate::error::{Result, TeraBoxError};

fn crypto_error(e: impl std::fmt::Display) -> TeraBoxError {
    TeraBoxError::Internal(format!("crypto: {e}"))
}

/// Hex digest over the digest crate's generic API: `Md5::digest()` now returns a generic `Array`
/// that has no `LowerHex`, so the bytes are formatted explicitly.
fn hex_digest<D: Digest>(data: &[u8]) -> String {
    let mut hasher = D::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `md5hex(password)` + its decimal length, the material the server expects RSA-wrapped.
///
/// A `"0"` is prefixed when the hex length is under 10; MD5 is always 32 chars, so that branch
/// can never fire — kept visible rather than silently dropped.
fn password_material(password: &str) -> Vec<u8> {
    let hex = hex_digest::<Md5>(password.as_bytes());
    format!("{hex}{}", hex.len()).into_bytes()
}

fn to_urlsafe(b64: &str) -> String {
    b64.replace('+', "-").replace('/', "_")
}

fn from_urlsafe(s: &str) -> String {
    s.replace('-', "+").replace('_', "/")
}

/// SHA-1 `"{client}-{seval}-{encpwd}-{email}-{browserid}-{random}"`, hex.
pub fn prand(seval: &str, encpwd: &str, email: &str, browserid: &str, random: &str) -> String {
    let combined = format!("web-{seval}-{encpwd}-{email}-{browserid}-{random}");
    hex_digest::<Sha1>(combined.as_bytes())
}

/// Recover the RSA public key from `getpubkey`'s `pp1`/`pp2`.
///
/// The construction is unusual and is reproduced exactly: the key is the 16 ASCII bytes of
/// `pp2`, the IV is the first 16 ASCII bytes of `pp1`, and the ciphertext is the base64 of `pp1[16..]`.
pub fn decrypt_pp(pp1: &str, pp2: &str) -> Result<String> {
    use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};

    let p1 = from_urlsafe(pp1);
    let p2 = from_urlsafe(pp2);
    if p1.len() < 16 || p2.len() != 16 {
        return Err(crypto_error("unexpected getpubkey material length"));
    }
    let cipher_text = base64::engine::general_purpose::STANDARD
        .decode(&p1[16..])
        .map_err(crypto_error)?;

    type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
    let mut buf = cipher_text;
    let plain = Aes128CbcDec::new_from_slices(p2.as_bytes(), &p1.as_bytes()[..16])
        .map_err(crypto_error)?
        .decrypt_padded::<Pkcs7>(&mut buf)
        .map_err(crypto_error)?;

    String::from_utf8(plain.to_vec()).map_err(crypto_error)
}

/// Parse a server-supplied RSA public key: PEM if it has armor, otherwise bare base64/DER.
fn public_key(pem: &str) -> Result<rsa::PublicKey> {
    use rsa::pkcs1::DecodeRsaPublicKey;
    use rsa::pkcs8::DecodePublicKey;

    let trimmed = pem.trim();
    if trimmed.contains("-----BEGIN") {
        let body: String = trimmed
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect::<Vec<_>>()
            .join("");
        let der = base64::engine::general_purpose::STANDARD
            .decode(from_urlsafe(&body))
            .map_err(crypto_error)?;
        if let Ok(key) = rsa::PublicKey::from_public_key_der(&der) {
            return Ok(key);
        }
        return rsa::PublicKey::from_pkcs1_der(&der).map_err(crypto_error);
    }
    let der = base64::engine::general_purpose::STANDARD
        .decode(from_urlsafe(trimmed))
        .map_err(crypto_error)?;
    if let Ok(key) = rsa::PublicKey::from_public_key_der(&der) {
        return Ok(key);
    }
    rsa::PublicKey::from_pkcs1_der(&der).map_err(crypto_error)
}

/// `pwd` for `passport/login`: RSA PKCS#1 v1.5 over the MD5 material, base64, then url-safe.
pub fn encrypt_password(password: &str, pubkey_pem: &str) -> Result<String> {
    use rsa::pkcs1v15::Pkcs1v15Encrypt;

    let cipher = public_key(pubkey_pem)?
        .encrypt(
            &mut getrandom::SysRng,
            Pkcs1v15Encrypt,
            &password_material(password),
        )
        .map_err(crypto_error)?;
    Ok(to_urlsafe(
        &base64::engine::general_purpose::STANDARD.encode(cipher),
    ))
}

/// The 32-byte invoker share key: the first 8 bytes (`"B8ec24ca"`) key the DES-ECB decryption of
/// `download_share_items`, and the full 32 bytes key the HMAC-SHA1 signing of `api/sharedownload`.
pub const INVOKER_SHARE_KEY: &[u8; 32] = b"B8ec24caf34ef7227c66767d29ffd3fb";

/// Lowercase 40-char hex of `HMAC-SHA1(INVOKER_SHARE_KEY, "{context}_{devuid}_{timestamp}")`,
/// used as the `sign` query parameter on `POST /api/sharedownload`.
pub fn sharedownload_sign(context: &str, devuid: &str, timestamp: u64) -> String {
    let message = format!("{context}_{devuid}_{timestamp}");
    let mut key_block = [0u8; 64];
    key_block[..INVOKER_SHARE_KEY.len()].copy_from_slice(INVOKER_SHARE_KEY);

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha1::new();
    inner.update(ipad);
    inner.update(message.as_bytes());
    let inner_hash = inner.finalize();

    let mut outer = Sha1::new();
    outer.update(opad);
    outer.update(inner_hash);
    let mac = outer.finalize();

    let mut hex = String::with_capacity(40);
    for b in mac {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// RC4 exactly as `api/home/info` ships it, base64-encoded: `sign = base64(rc4(sign3, sign1))`.
///
/// `sign2` of the same answer is that algorithm as JavaScript source. Implemented rather than
/// evaluated — running a response string as code would hand the service arbitrary execution inside
/// the client — and kept as a standalone reference primitive (`api/filemetas` remains the sole
/// active drive mint). Live-confirmed 2026-11-27.
///
/// Key = `sign3` (32 hex chars today, constant per session: it varies per account, not per call),
/// data = `sign1` (40 hex chars, fresh per call, bound to `timestamp`). The alphabet is plain
/// base64, not url-safe: the encoder is stock base64 and the value is query-encoded on the way out.
pub fn home_info_sign(sign1: &str, sign3: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(rc4(sign3.as_bytes(), sign1.as_bytes()))
}

/// RC4: KSA over the key repeated to 256 bytes, PRGA xored over the data one byte at a time — the
/// byte-for-byte shape of the function `sign2` contains.
fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    if key.is_empty() {
        // Not a case the endpoint produces (`sign3` is always present); an empty key would make
        // the digest meaningless, so nothing is claimed rather than inventing a keystream.
        return Vec::new();
    }
    let mut state: [u8; 256] = std::array::from_fn(|i| i as u8);
    let mut j = 0u8;
    for i in 0..256 {
        j = j.wrapping_add(state[i]).wrapping_add(key[i % key.len()]);
        state.swap(i, j as usize);
    }
    let mut out = Vec::with_capacity(data.len());
    let (mut i, mut j) = (0u8, 0u8);
    for byte in data {
        i = i.wrapping_add(1);
        j = j.wrapping_add(state[i as usize]);
        state.swap(i as usize, j as usize);
        let k = state[(state[i as usize].wrapping_add(state[j as usize])) as usize];
        out.push(byte ^ k);
    }
    out
}

/// Decrypt the base64-encoded `download_share_items` payload returned by `api/invoker/ack`.
///
/// Base64-decode, decrypt each 8-byte block with DES-ECB using the 8-byte key `"B8ec24ca"`
/// (or 3-key 3DES-ECB with `"B8ec24caf34ef7227c66767d"` if the server switches to distinct subkeys),
/// and strip trailing zero or PKCS#5 padding.
pub fn decrypt_invoker_share_items(b64: &str) -> Result<String> {
    let trimmed = b64.trim();
    if trimmed.starts_with('[') {
        return Ok(trimmed.to_string());
    }
    let clean: String = trimmed
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let cipher = base64::engine::general_purpose::STANDARD
        .decode(from_urlsafe(&clean))
        .map_err(crypto_error)?;
    if cipher.is_empty() || !cipher.len().is_multiple_of(8) {
        return Err(crypto_error(format!(
            "invoker share items ciphertext length {} is not a non-zero multiple of 8",
            cipher.len()
        )));
    }

    let k1 = u64::from_be_bytes(INVOKER_SHARE_KEY[0..8].try_into().expect("8 bytes"));
    let ks1 = des_subkeys(k1);
    let mut out = Vec::with_capacity(cipher.len());
    let (blocks, _) = cipher.as_chunks::<8>();
    for chunk in blocks {
        let block = u64::from_be_bytes(*chunk);
        let plain = des_crypt_block(block, &ks1, true);
        out.extend_from_slice(&plain.to_be_bytes());
    }
    if let Some(s) = unpad_and_parse_json(&out) {
        return Ok(s);
    }

    // Fallback: 3-key 3DES-ECB (D_K1(E_K2(D_K3(block)))) using the 24-byte prefix of INVOKER_SHARE_KEY.
    let k2 = u64::from_be_bytes(INVOKER_SHARE_KEY[8..16].try_into().expect("8 bytes"));
    let k3 = u64::from_be_bytes(INVOKER_SHARE_KEY[16..24].try_into().expect("8 bytes"));
    let ks2 = des_subkeys(k2);
    let ks3 = des_subkeys(k3);
    out.clear();
    for chunk in blocks {
        let block = u64::from_be_bytes(*chunk);
        let step1 = des_crypt_block(block, &ks3, true);
        let step2 = des_crypt_block(step1, &ks2, false);
        let plain = des_crypt_block(step2, &ks1, true);
        out.extend_from_slice(&plain.to_be_bytes());
    }
    unpad_and_parse_json(&out)
        .ok_or_else(|| crypto_error("decrypted invoker share items is not valid JSON"))
}

#[cfg(test)]
pub(crate) fn encrypt_invoker_share_items(plain_json: &str) -> String {
    let k1 = u64::from_be_bytes(INVOKER_SHARE_KEY[0..8].try_into().expect("8 bytes"));
    let ks1 = des_subkeys(k1);
    let bytes = plain_json.as_bytes();
    let pad = 8 - (bytes.len() % 8);
    let mut padded = Vec::with_capacity(bytes.len() + pad);
    padded.extend_from_slice(bytes);
    padded.extend(std::iter::repeat_n(0u8, pad));
    let mut cipher = Vec::with_capacity(padded.len());
    for chunk in padded.as_chunks::<8>().0 {
        let block = u64::from_be_bytes(*chunk);
        let enc = des_crypt_block(block, &ks1, false);
        cipher.extend_from_slice(&enc.to_be_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(cipher)
}

fn unpad_and_parse_json(bytes: &[u8]) -> Option<String> {
    let mut slice = bytes;
    while slice.last() == Some(&0) {
        slice = &slice[..slice.len() - 1];
    }
    if let Some(&last) = slice.last()
        && (1..=8).contains(&last)
        && slice.len() >= last as usize
        && slice[slice.len() - last as usize..]
            .iter()
            .all(|&b| b == last)
    {
        slice = &slice[..slice.len() - last as usize];
    }
    let text = std::str::from_utf8(slice).ok()?.trim();
    serde_json::from_str::<serde_json::Value>(text).ok()?;
    Some(text.to_string())
}

// Standard FIPS 46-3 DES block cipher tables and operations.
const DES_IP: [u8; 64] = [
    58, 50, 42, 34, 26, 18, 10, 2, 60, 52, 44, 36, 28, 20, 12, 4, 62, 54, 46, 38, 30, 22, 14, 6,
    64, 56, 48, 40, 32, 24, 16, 8, 57, 49, 41, 33, 25, 17, 9, 1, 59, 51, 43, 35, 27, 19, 11, 3, 61,
    53, 45, 37, 29, 21, 13, 5, 63, 55, 47, 39, 31, 23, 15, 7,
];

const DES_FP: [u8; 64] = [
    40, 8, 48, 16, 56, 24, 64, 32, 39, 7, 47, 15, 55, 23, 63, 31, 38, 6, 46, 14, 54, 22, 62, 30,
    37, 5, 45, 13, 53, 21, 61, 29, 36, 4, 44, 12, 52, 20, 60, 28, 35, 3, 43, 11, 51, 19, 59, 27,
    34, 2, 42, 10, 50, 18, 58, 26, 33, 1, 41, 9, 49, 17, 57, 25,
];

const DES_E: [u8; 48] = [
    32, 1, 2, 3, 4, 5, 4, 5, 6, 7, 8, 9, 8, 9, 10, 11, 12, 13, 12, 13, 14, 15, 16, 17, 16, 17, 18,
    19, 20, 21, 20, 21, 22, 23, 24, 25, 24, 25, 26, 27, 28, 29, 28, 29, 30, 31, 32, 1,
];

const DES_P: [u8; 32] = [
    16, 7, 20, 21, 29, 12, 28, 17, 1, 15, 23, 26, 5, 18, 31, 10, 2, 8, 24, 14, 32, 27, 3, 9, 19,
    13, 30, 6, 22, 11, 4, 25,
];

const DES_PC1: [u8; 56] = [
    57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18, 10, 2, 59, 51, 43, 35, 27, 19, 11, 3, 60,
    52, 44, 36, 63, 55, 47, 39, 31, 23, 15, 7, 62, 54, 46, 38, 30, 22, 14, 6, 61, 53, 45, 37, 29,
    21, 13, 5, 28, 20, 12, 4,
];

const DES_PC2: [u8; 48] = [
    14, 17, 11, 24, 1, 5, 3, 28, 15, 6, 21, 10, 23, 19, 12, 4, 26, 8, 16, 7, 27, 20, 13, 2, 41, 52,
    31, 37, 47, 55, 30, 40, 51, 45, 33, 48, 44, 49, 39, 56, 34, 53, 46, 42, 50, 36, 29, 32,
];

const DES_SHIFTS: [u8; 16] = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1];

const DES_S: [[[u8; 16]; 4]; 8] = [
    [
        [14, 4, 13, 1, 2, 15, 11, 8, 3, 10, 6, 12, 5, 9, 0, 7],
        [0, 15, 7, 4, 14, 2, 13, 1, 10, 6, 12, 11, 9, 5, 3, 8],
        [4, 1, 14, 8, 13, 6, 2, 11, 15, 12, 9, 7, 3, 10, 5, 0],
        [15, 12, 8, 2, 4, 9, 1, 7, 5, 11, 3, 14, 10, 0, 6, 13],
    ],
    [
        [15, 1, 8, 14, 6, 11, 3, 4, 9, 7, 2, 13, 12, 0, 5, 10],
        [3, 13, 4, 7, 15, 2, 8, 14, 12, 0, 1, 10, 6, 9, 11, 5],
        [0, 14, 7, 11, 10, 4, 13, 1, 5, 8, 12, 6, 9, 3, 2, 15],
        [13, 8, 10, 1, 3, 15, 4, 2, 11, 6, 7, 12, 0, 5, 14, 9],
    ],
    [
        [10, 0, 9, 14, 6, 3, 15, 5, 1, 13, 12, 7, 11, 4, 2, 8],
        [13, 7, 0, 9, 3, 4, 6, 10, 2, 8, 5, 14, 12, 11, 15, 1],
        [13, 6, 4, 9, 8, 15, 3, 0, 11, 1, 2, 12, 5, 10, 14, 7],
        [1, 10, 13, 0, 6, 9, 8, 7, 4, 15, 14, 3, 11, 5, 2, 12],
    ],
    [
        [7, 13, 14, 3, 0, 6, 9, 10, 1, 2, 8, 5, 11, 12, 4, 15],
        [13, 8, 11, 5, 6, 15, 0, 3, 4, 7, 2, 12, 1, 10, 14, 9],
        [10, 6, 9, 0, 12, 11, 7, 13, 15, 1, 3, 14, 5, 2, 8, 4],
        [3, 15, 0, 6, 10, 1, 13, 8, 9, 4, 5, 11, 12, 7, 2, 14],
    ],
    [
        [2, 12, 4, 1, 7, 10, 11, 6, 8, 5, 3, 15, 13, 0, 14, 9],
        [14, 11, 2, 12, 4, 7, 13, 1, 5, 0, 15, 10, 3, 9, 8, 6],
        [4, 2, 1, 11, 10, 13, 7, 8, 15, 9, 12, 5, 6, 3, 0, 14],
        [11, 8, 12, 7, 1, 14, 2, 13, 6, 15, 0, 9, 10, 4, 5, 3],
    ],
    [
        [12, 1, 10, 15, 9, 2, 6, 8, 0, 13, 3, 4, 14, 7, 5, 11],
        [10, 15, 4, 2, 7, 12, 9, 5, 6, 1, 13, 14, 0, 11, 3, 8],
        [9, 14, 15, 5, 2, 8, 12, 3, 7, 0, 4, 10, 1, 13, 11, 6],
        [4, 3, 2, 12, 9, 5, 15, 10, 11, 14, 1, 7, 6, 0, 8, 13],
    ],
    [
        [4, 11, 2, 14, 15, 0, 8, 13, 3, 12, 9, 7, 5, 10, 6, 1],
        [13, 0, 11, 7, 4, 9, 1, 10, 14, 3, 5, 12, 2, 15, 8, 6],
        [1, 4, 11, 13, 12, 3, 7, 14, 10, 15, 6, 8, 0, 5, 9, 2],
        [6, 11, 13, 8, 1, 4, 10, 7, 9, 5, 0, 15, 14, 2, 3, 12],
    ],
    [
        [13, 2, 8, 4, 6, 15, 11, 1, 10, 9, 3, 14, 5, 0, 12, 7],
        [1, 15, 13, 8, 10, 3, 7, 4, 12, 5, 6, 11, 0, 14, 9, 2],
        [7, 11, 4, 1, 9, 12, 14, 2, 0, 6, 10, 13, 15, 3, 5, 8],
        [2, 1, 14, 7, 4, 10, 8, 13, 15, 12, 9, 0, 3, 5, 6, 11],
    ],
];

fn des_permute(val: u64, in_bits: u8, table: &[u8]) -> u64 {
    let mut out = 0u64;
    for &pos in table {
        out = (out << 1) | ((val >> (in_bits - pos)) & 1);
    }
    out
}

fn des_subkeys(key: u64) -> [u64; 16] {
    let cd = des_permute(key, 64, &DES_PC1);
    let mut c = ((cd >> 28) & 0x0fff_ffff) as u32;
    let mut d = (cd & 0x0fff_ffff) as u32;
    let mut subkeys = [0u64; 16];
    for (i, &shift) in DES_SHIFTS.iter().enumerate() {
        c = ((c << shift) | (c >> (28 - shift))) & 0x0fff_ffff;
        d = ((d << shift) | (d >> (28 - shift))) & 0x0fff_ffff;
        let combined = ((c as u64) << 28) | (d as u64);
        subkeys[i] = des_permute(combined, 56, &DES_PC2);
    }
    subkeys
}

fn des_f(r: u32, k: u64) -> u32 {
    let er = des_permute(r as u64, 32, &DES_E) ^ k;
    let mut s_out = 0u32;
    for (i, sbox) in DES_S.iter().enumerate() {
        let six = ((er >> (42 - 6 * i)) & 0x3f) as usize;
        let row = ((six & 0x20) >> 4) | (six & 1);
        let col = (six >> 1) & 0x0f;
        s_out = (s_out << 4) | (sbox[row][col] as u32);
    }
    des_permute(s_out as u64, 32, &DES_P) as u32
}

fn des_crypt_block(block: u64, subkeys: &[u64; 16], decrypt: bool) -> u64 {
    let ip = des_permute(block, 64, &DES_IP);
    let mut l = (ip >> 32) as u32;
    let mut r = ip as u32;
    for i in 0..16 {
        let k = if decrypt { subkeys[15 - i] } else { subkeys[i] };
        let next_l = r;
        let next_r = l ^ des_f(r, k);
        l = next_l;
        r = next_r;
    }
    let preoutput = ((r as u64) << 32) | (l as u64);
    des_permute(preoutput, 64, &DES_FP)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn des_round_trips_and_matches_standard_vector() {
        // Standard NIST / FIPS 46-3 vector: key = 0x133457799BBCDFF1, plain = 0x0123456789ABCDEF
        // -> cipher = 0x85E813540F0AB405
        let ks = des_subkeys(0x1334_5779_9BBC_DFF1);
        let enc = des_crypt_block(0x0123_4567_89AB_CDEF, &ks, false);
        assert_eq!(enc, 0x85E8_1354_0F0A_B405);
        let dec = des_crypt_block(enc, &ks, true);
        assert_eq!(dec, 0x0123_4567_89AB_CDEF);
    }

    #[test]
    fn invoker_share_items_round_trip_decryption() {
        let sample = r#"[{"isdir":0,"path":"/video.mp4","fs_id":42,"size":1024,"dlink":"https://d.terabox.com/file/abc"}]"#;
        let encrypted = encrypt_invoker_share_items(sample);
        let decrypted = decrypt_invoker_share_items(&encrypted).expect("decrypt");
        assert_eq!(decrypted, sample);
    }

    #[test]
    fn sharedownload_sign_matches_hmac_sha1_hex() {
        let sig = sharedownload_sign("ctx123", "TBIMXV2-O_deadbeef", 1_700_000_000);
        assert_eq!(sig.len(), 40); // 20-byte SHA-1 in lowercase hex is 40 chars
        assert!(
            sig.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }

    #[test]
    fn rc4_matches_the_published_vector() {
        // The canonical RC4 vector: key "Key", plaintext "Plaintext" → BBF316E8D940AF0AD3.
        let hex: String = rc4(b"Key", b"Plaintext")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hex, "bbf316e8d940af0ad3");
        assert!(rc4(b"", b"Plaintext").is_empty());
    }

    #[test]
    fn home_info_sign_matches_a_captured_live_pair() {
        // Captured 2026-11-27 against www.terabox.com: this pair, minted by the server's own
        // `sign2`, unlocked `api/download?type=dlink` with `errno 0` and a live CDN link. The
        // nonces are one-time and long expired; nothing secret survives the capture.
        let sign1 = "4b603b2ce5e8c2376efee950ca8429862b7a528d";
        let sign3 = "6556e16d6c8abba7071389adc782706b";
        assert_eq!(
            home_info_sign(sign1, sign3),
            "Ubgbzosk+3CZD0rddkXzPiA8ldvUMrDltxnQn+JkDpwnOth2gk2Z6Q=="
        );
        // Forty keystream bytes encode to a fixed 56 characters of standard base64.
        assert_eq!(home_info_sign(sign1, sign3).len(), 56);
        // An empty pair answers nothing: sending it would only spend a request on `errno 113`.
        assert!(home_info_sign("", "").is_empty());
    }
}
