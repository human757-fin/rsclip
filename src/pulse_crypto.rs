use anyhow::{anyhow, Result};
use ring::{
  aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM},
  digest::{digest, SHA256},
  rand::{SecureRandom, SystemRandom},
};

pub fn random<const N: usize>() -> Result<[u8; N]> {
  let mut bytes = [0; N];
  SystemRandom::new()
    .fill(&mut bytes)
    .map_err(|_| anyhow!("Could not generate a secure Umbra connection."))?;
  Ok(bytes)
}

pub fn hex(bytes: &[u8]) -> String {
  bytes.iter().map(|value| format!("{value:02x}")).collect()
}

pub fn sha256(bytes: &[u8]) -> String {
  hex(digest(&SHA256, bytes).as_ref())
}

pub fn encrypt(key: &[u8], nonce: [u8; 12], aad: &str, bytes: &mut Vec<u8>) -> Result<()> {
  let key =
    UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow!("Invalid Umbra encryption key."))?;
  LessSafeKey::new(key)
    .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(aad), bytes)
    .map_err(|_| anyhow!("Could not encrypt the clip."))
}

pub fn decrypt<'a>(
  key: &[u8],
  nonce: [u8; 12],
  aad: &str,
  bytes: &'a mut [u8],
) -> Result<&'a [u8]> {
  let key =
    UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow!("Invalid Umbra connection key."))?;
  LessSafeKey::new(key)
    .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(aad), bytes)
    .map(|plaintext| &*plaintext)
    .map_err(|_| {
      anyhow!("Could not verify the approved Umbra connection. Start another connection.")
    })
}
