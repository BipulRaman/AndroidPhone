//! ADB RSA authentication.
//!
//! The emulator pre-authorizes the key pair it finds in its user home (`adbkey`, `adbkey.pub`),
//! passing the public key to the guest at boot. When that home has no key, the emulator copies
//! Android Studio's `%USERPROFILE%\.android\adbkey` if there is one, so a PC without Android Studio
//! would have none. Droidport therefore generates its own key pair before the first launch.

use std::path::Path;

use anyhow::Result;
use base64::Engine;
use rsa::PrivateKey;
use rsa::pkcs8::{DecodePrivateKey, EncodePrivateKey, LineEnding};
use rsa::traits::PublicKeyParts;

pub const TOKEN: u32 = 1;
pub const SIGNATURE: u32 = 2;
pub const RSAPUBLICKEY: u32 = 3;

pub fn load_private_key() -> Option<PrivateKey> {
    let pem = std::fs::read_to_string(crate::paths::user_home().join("adbkey")).ok()?;
    PrivateKey::from_pkcs8_pem(&pem).ok()
}

/// adbd verifies the token as if it were a SHA-1 digest: PKCS#1 v1.5 with the SHA-1 DigestInfo.
pub fn sign_token(key: &PrivateKey, token: &[u8]) -> Result<Vec<u8>> {
    Ok(key.sign(rsa::pkcs1v15::Pkcs1v15Sign::new::<sha1::Sha1>(), token)?)
}

pub fn load_public_key() -> Option<Vec<u8>> {
    let mut v = std::fs::read(crate::paths::user_home().join("adbkey.pub")).ok()?;
    while v.last().is_some_and(|b| b.is_ascii_whitespace()) {
        v.pop();
    }
    v.push(0);
    Some(v)
}

const WORDS: usize = 32; // 2048-bit modulus as 64-bit limbs

fn ge(a: &[u64; WORDS], b: &[u64; WORDS]) -> bool {
    for i in (0..WORDS).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

fn sub_in_place(a: &mut [u64; WORDS], b: &[u64; WORDS]) {
    let mut borrow = false;
    for i in 0..WORDS {
        let (d1, b1) = a[i].overflowing_sub(b[i]);
        let (d2, b2) = d1.overflowing_sub(borrow as u64);
        a[i] = d2;
        borrow = b1 || b2;
    }
}

/// adbd's public key encoding (AOSP `android_pubkey_encode`): little-endian
/// `{ u32 words=64, u32 n0inv, u8 n[256], u8 rr[256], u32 e }` (524 bytes).
pub fn android_pubkey(key: &PrivateKey) -> Result<Vec<u8>> {
    let be = key.n_bytes();
    anyhow::ensure!(be.len() == WORDS * 8, "adb keys must be 2048-bit (got {} bits)", be.len() * 8);
    anyhow::ensure!(key.e_bytes().as_ref() == [1, 0, 1], "adb keys must use exponent 65537");
    let mut n = [0u64; WORDS];
    for (i, b) in be.iter().rev().enumerate() {
        n[i / 8] |= (*b as u64) << ((i % 8) * 8);
    }
    // n0inv = -1 / n mod 2^32 (Newton: each step doubles the number of correct low bits).
    let n0 = n[0] as u32;
    let mut inv = n0;
    for _ in 0..5 {
        inv = inv.wrapping_mul(2u32.wrapping_sub(n0.wrapping_mul(inv)));
    }
    let n0inv = inv.wrapping_neg();
    // rr = (2^2048)^2 mod n, by modular doubling of 1.
    let mut r = [0u64; WORDS];
    r[0] = 1;
    for _ in 0..(2 * WORDS * 64) {
        let mut carry = 0u64;
        for limb in r.iter_mut() {
            let top = *limb >> 63;
            *limb = (*limb << 1) | carry;
            carry = top;
        }
        if carry == 1 || ge(&r, &n) {
            sub_in_place(&mut r, &n);
        }
    }
    let mut out = Vec::with_capacity(524);
    out.extend_from_slice(&((WORDS * 2) as u32).to_le_bytes());
    out.extend_from_slice(&n0inv.to_le_bytes());
    for limb in n {
        out.extend_from_slice(&limb.to_le_bytes());
    }
    for limb in r {
        out.extend_from_slice(&limb.to_le_bytes());
    }
    out.extend_from_slice(&65537u32.to_le_bytes());
    Ok(out)
}

/// The `adbkey.pub` line for a private key.
pub fn pubkey_line(key: &PrivateKey) -> Result<String> {
    Ok(format!("{} droidport@windows\n", base64::engine::general_purpose::STANDARD.encode(android_pubkey(key)?)))
}

/// Creates `adbkey`/`adbkey.pub` in `home` unless both already exist. Returns true if created.
pub fn ensure_key(home: &Path) -> Result<bool> {
    let (private, public) = (home.join("adbkey"), home.join("adbkey.pub"));
    if private.exists() && public.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(home)?;
    let key = PrivateKey::new(&mut getrandom::SysRng, 2048)?;
    let pem = key.to_pkcs8_pem(LineEnding::LF)?;
    std::fs::write(&public, pubkey_line(&key)?)?;
    std::fs::write(&private, pem.as_bytes())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Throwaway 1024-bit key used only by this test.
    const TEST_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIICdgIBADANBgkqhkiG9w0BAQEFAASCAmAwggJcAgEAAoGBAJrSGN7Y7Sbw+qiS
/k4/OLPU7kvAkIdyg4OAI5n/WSSQCebX6T2tgtQ8qdALZtURzuqapHxC0c0KHnxU
yIHx9Tz+HdPcTuZ9VQIOeIr7lc6W9bJ6DoYyr1r4d0AQj+qN2psONdTwa9pw1L4Q
mSaIjnOxdPsKWChd3f76b3V03YWFAgMBAAECgYA4iH1yam32qUouYjagZe+Toy48
1R0xiHxDeXgGlLp9YmdrNu5BimlajKhJgtBS/4S6ICvuAAxSPd6x8dehs7Ojt5GV
iwa5xNyXciA1d3aGpXPTbwn72mlTB8Fl3tddpznKWSoWKaMx0c0B0A01uz9XDPA4
elipdEw1CMB2FukChQJBAMPkaEbY/V+hOWMrX63BjmJMdSybjFwgDJiDaJD9q65d
ecU0cUEBLUewbSYTqVrqTlFF425miT/ltAWGhMfAj6sCQQDKU3efYoouSkWbe9B0
Tsyey71n1c+BEyWrluKcQlzXQfpTXdf9lDWo7Kacze8qRU9nJSOggphbUr8kTg3K
Zs+PAkB2foShToK9xQ2sskD3Hx0c0vkSGalm1LAp1Vt8USX3nG2bX6SeWLLmKY9s
t/n6l772JJt1XarqLu2dZgiNuCpvAkEApCDJrXYWei6uAM+T7oXt3/OPFqiPyDls
GaIw+mmrPsO6+d3q1T5huUMgdZtpJHVNUHMET7UhOxQJEr5u2X5FaQJACw9Zw5cv
bgPvWHqHdWAhy1BKwcoG2Wcu/eUa1RTdYNNZidZUA6pCWi5WkVwMvtJxWAHRoX2H
ji5/N7X+Kk5Jdw==
-----END PRIVATE KEY-----";

    #[test]
    fn signature_is_pkcs1_sha1_over_raw_token() {
        let key = PrivateKey::from_pkcs8_pem(TEST_KEY).unwrap();
        let token = [7u8; 20];
        let sig = sign_token(&key, &token).unwrap();
        assert_eq!(sig.len(), 128);
        key.to_public_key()
            .verify(rsa::pkcs1v15::Pkcs1v15Sign::new::<sha1::Sha1>(), &token, &sig)
            .unwrap();
    }

    #[test]
    fn generated_key_round_trips_in_adb_format() {
        let dir = std::env::temp_dir().join(format!("dp-adbkey-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ensure_key(&dir).unwrap());
        assert!(!ensure_key(&dir).unwrap());
        let key = PrivateKey::from_pkcs8_pem(&std::fs::read_to_string(dir.join("adbkey")).unwrap()).unwrap();
        let line = std::fs::read_to_string(dir.join("adbkey.pub")).unwrap();
        let raw = base64::engine::general_purpose::STANDARD.decode(line.split(' ').next().unwrap()).unwrap();
        assert_eq!(raw.len(), 524);
        assert_eq!(u32::from_le_bytes(raw[0..4].try_into().unwrap()), 64);
        let n0inv = u32::from_le_bytes(raw[4..8].try_into().unwrap());
        let n0 = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        assert_eq!(n0.wrapping_mul(n0inv), u32::MAX, "n0inv must be -1/n0 mod 2^32");
        assert_eq!(&raw[520..], &65537u32.to_le_bytes());
        assert_eq!(raw, android_pubkey(&key).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_non_2048_bit_keys() {
        let key = PrivateKey::from_pkcs8_pem(TEST_KEY).unwrap();
        assert!(android_pubkey(&key).is_err());
    }
}