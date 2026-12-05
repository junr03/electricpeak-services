use aes_gcm::{
    aead::{Aead, AeadCore, KeyInit, OsRng},
    Aes256Gcm, Key, Nonce,
};
use anyhow::{anyhow, bail, Result};

/// Encrypt a secret (Plaid access_token) for storage. Output: 12-byte nonce || ciphertext.
pub fn encrypt(key: &[u8; 32], plaintext: &str) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ct = cipher
        .encrypt(&nonce, plaintext.as_bytes())
        .map_err(|_| anyhow!("encryption failed"))?;
    let mut out = nonce.to_vec();
    out.extend(ct);
    Ok(out)
}

pub fn decrypt(key: &[u8; 32], data: &[u8]) -> Result<String> {
    if data.len() < 13 {
        bail!("ciphertext too short");
    }
    let (nonce, ct) = data.split_at(12);
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let pt = cipher
        .decrypt(Nonce::from_slice(nonce), ct)
        .map_err(|_| anyhow!("decryption failed (wrong TOKEN_ENCRYPTION_KEY?)"))?;
    Ok(String::from_utf8(pt)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let key = [7u8; 32];
        let ct = encrypt(&key, "access-sandbox-abc").unwrap();
        assert!(!ct.windows(6).any(|w| w == b"access"));
        assert_eq!(decrypt(&key, &ct).unwrap(), "access-sandbox-abc");
    }

    #[test]
    fn wrong_key_fails() {
        let ct = encrypt(&[1u8; 32], "x").unwrap();
        assert!(decrypt(&[2u8; 32], &ct).is_err());
    }
}
