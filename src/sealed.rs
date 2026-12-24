//! Values a client is given to hand back, such as a list's cursor: sealed (AES-256-GCM) with a
//! key derived from the auth secret, so they can't be read, made up or changed, and are only
//! taken in the context they were made for.

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub(crate) struct Sealer(LessSafeKey);

impl Sealer {
    /// The sealer of one use of the secret, which `purpose` names.
    pub(crate) fn new(secret: &[u8], purpose: &str) -> Result<Self> {
        let derived = hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA256, secret),
            purpose.as_bytes(),
        );
        let key = UnboundKey::new(&AES_256_GCM, derived.as_ref())
            .map_err(|_| anyhow::anyhow!("no sealing key"))?;
        Ok(Self(LessSafeKey::new(key)))
    }

    pub(crate) fn seal(&self, value: &impl Serialize, context: &[u8]) -> Result<String> {
        let mut nonce = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("no random bytes"))?;
        let mut body = serde_json::to_vec(value)?;
        self.0
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(context),
                &mut body,
            )
            .map_err(|_| anyhow::anyhow!("a value couldn't be sealed"))?;
        let mut sealed = nonce.to_vec();
        sealed.append(&mut body);
        Ok(B64.encode(sealed))
    }

    /// What `raw` seals, if it was sealed for this context.
    pub(crate) fn open<T: DeserializeOwned>(&self, raw: &str, context: &[u8]) -> Option<T> {
        let mut sealed = B64.decode(raw).ok()?;
        if sealed.len() <= NONCE_LEN {
            return None;
        }
        let mut body = sealed.split_off(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(&sealed).ok()?;
        let plain = self
            .0
            .open_in_place(nonce, Aad::from(context), &mut body)
            .ok()?;
        serde_json::from_slice(plain).ok()
    }
}
