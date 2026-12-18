//! Password encryption: Argon2id key derivation + AES-256-GCM.
//!
//! - A random 16-byte salt per archive means every archive gets a different key,
//!   even with the same password.
//! - Every compressed block and the index are sealed separately. The nonce is
//!   `domain (4 bytes) || counter (8 bytes)`: domain 0 = block number, domain 1 =
//!   the index. With a unique key per archive these nonces never repeat.
//! - The archive header is the associated data of every seal, so changing the KDF
//!   parameters, swapping blocks between positions, or editing any byte makes
//!   decryption fail. The encrypted index holds every block's offset and length,
//!   so truncation or removal of blocks is caught too.

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{AeadInOut, KeyInit};
use anyhow::{Result, anyhow, ensure};
use zeroize::Zeroizing;

pub const KDF_HEADER_LEN: usize = 29;
pub const TAG_LEN: usize = 16;
const KDF_ARGON2ID: u8 = 1;

pub const DOMAIN_BLOCK: u32 = 0;
pub const DOMAIN_INDEX: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kdf {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
    pub salt: [u8; 16],
}

impl Kdf {
    /// 256 MiB, 3 passes: ~0.5-1 s on a laptop, per password guess.
    pub fn new_random() -> Result<Kdf> {
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt).map_err(|e| anyhow!("no secure random source: {e}"))?;
        Ok(Kdf { m_kib: 256 * 1024, t: 3, p: 1, salt })
    }

    pub fn encode(&self) -> [u8; KDF_HEADER_LEN] {
        let mut h = [0u8; KDF_HEADER_LEN];
        h[0] = KDF_ARGON2ID;
        h[1..5].copy_from_slice(&self.m_kib.to_le_bytes());
        h[5..9].copy_from_slice(&self.t.to_le_bytes());
        h[9..13].copy_from_slice(&self.p.to_le_bytes());
        h[13..].copy_from_slice(&self.salt);
        h
    }

    pub fn decode(h: &[u8]) -> Result<Kdf> {
        ensure!(h.len() == KDF_HEADER_LEN && h[0] == KDF_ARGON2ID, "unknown key derivation in archive");
        let u = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
        let k = Kdf { m_kib: u(1), t: u(5), p: u(9), salt: h[13..].try_into().unwrap() };
        // bounds: a hostile header must not make us burn unlimited memory/time
        ensure!(
            (8 * 1024..=4 * 1024 * 1024).contains(&k.m_kib) && (1..=16).contains(&k.t) && (1..=16).contains(&k.p),
            "unreasonable key derivation parameters in archive"
        );
        Ok(k)
    }

    pub fn derive(&self, password: &[u8]) -> Result<Key> {
        use argon2::{Algorithm, Argon2, Params, Version};
        ensure!(!password.is_empty(), "empty password");
        let params = Params::new(self.m_kib, self.t, self.p, Some(32)).map_err(|e| anyhow!("argon2: {e}"))?;
        let mut key = Zeroizing::new([0u8; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(password, &self.salt, key.as_mut())
            .map_err(|e| anyhow!("argon2: {e}"))?;
        let cipher = Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| anyhow!("bad key length"))?;
        Ok(Key { cipher })
    }
}

pub struct Key {
    cipher: Aes256Gcm,
}

fn nonce(domain: u32, counter: u64) -> aes_gcm::Nonce<aes_gcm::aead::consts::U12> {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(&domain.to_be_bytes());
    n[4..].copy_from_slice(&counter.to_be_bytes());
    n.into()
}

impl Key {
    /// Encrypt `buf` in place and append the 16-byte tag.
    pub fn seal(&self, domain: u32, counter: u64, aad: &[u8], buf: &mut Vec<u8>) -> Result<()> {
        self.cipher
            .encrypt_in_place(&nonce(domain, counter), aad, buf)
            .map_err(|_| anyhow!("encryption failed"))
    }

    /// Verify and decrypt in place (removes the tag).
    pub fn open(&self, domain: u32, counter: u64, aad: &[u8], buf: &mut Vec<u8>) -> Result<()> {
        ensure!(buf.len() >= TAG_LEN, "encrypted data truncated");
        self.cipher
            .decrypt_in_place(&nonce(domain, counter), aad, buf)
            .map_err(|_| anyhow!("wrong password, or the archive was modified/corrupted"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open() {
        let mut k = Kdf::new_random().unwrap();
        k.m_kib = 8 * 1024; // keep the test fast
        k.t = 1;
        assert_eq!(Kdf::decode(&k.encode()).unwrap(), k);
        let key = k.derive(b"hunter2").unwrap();
        let mut b = b"secret data".to_vec();
        key.seal(DOMAIN_BLOCK, 7, b"hdr", &mut b).unwrap();
        assert_ne!(&b[..11], b"secret data");
        let sealed = b.clone();
        key.open(DOMAIN_BLOCK, 7, b"hdr", &mut b).unwrap();
        assert_eq!(b, b"secret data");
        // wrong position, wrong header, wrong password, flipped bit
        for (dom, ctr, aad) in [(DOMAIN_BLOCK, 8, &b"hdr"[..]), (DOMAIN_INDEX, 7, b"hdr"), (DOMAIN_BLOCK, 7, b"hdX")] {
            let mut x = sealed.clone();
            assert!(key.open(dom, ctr, aad, &mut x).is_err());
        }
        let mut x = sealed.clone();
        assert!(k.derive(b"hunter3").unwrap().open(DOMAIN_BLOCK, 7, b"hdr", &mut x).is_err());
        let mut x = sealed.clone();
        x[3] ^= 1;
        assert!(key.open(DOMAIN_BLOCK, 7, b"hdr", &mut x).is_err());
        // hostile parameters rejected
        let mut h = k.encode();
        h[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Kdf::decode(&h).is_err());
    }
}
