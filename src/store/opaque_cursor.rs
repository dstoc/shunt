//! Fixed-size AEAD cursor envelopes with purpose-specific keys and scoped associated data.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    aead::{Aad, LessSafeKey, Nonce},
    hmac,
    rand::{SecureRandom, SystemRandom},
};
const VERSION: u8 = 1;
const SALT_END: usize = 17;
const HEADER_LEN: usize = SALT_END + ring::aead::NONCE_LEN;

pub(super) const fn encoded_len<const N: usize>() -> usize {
    ((HEADER_LEN + N + ring::aead::MAX_TAG_LEN) * 4).div_ceil(3)
}

pub(super) fn seal<const N: usize>(
    seed: &hmac::Key,
    scope: &[u8],
    record: [u8; N],
) -> Option<String> {
    let mut envelope = vec![0; HEADER_LEN + N + ring::aead::MAX_TAG_LEN];
    envelope[0] = VERSION;
    // Independent per-token key salt and nonce avoid persisted nonce state.
    SystemRandom::new()
        .fill(&mut envelope[1..HEADER_LEN])
        .ok()?;
    let key = cipher(seed, &envelope[1..SALT_END]);
    let nonce = Nonce::try_assume_unique_for_key(&envelope[SALT_END..HEADER_LEN]).ok()?;
    let (body, tag) = envelope[HEADER_LEN..].split_at_mut(N);
    body.copy_from_slice(&record);
    let sealed = key
        .seal_in_place_separate_tag(nonce, Aad::from(scope), body)
        .ok()?;
    tag.copy_from_slice(sealed.as_ref());
    Some(URL_SAFE_NO_PAD.encode(envelope))
}

pub(super) fn open<const N: usize>(seed: &hmac::Key, scope: &[u8], token: &str) -> Option<[u8; N]> {
    let len = HEADER_LEN + N + ring::aead::MAX_TAG_LEN;
    if token.len() != encoded_len::<N>() {
        return None;
    }
    let mut envelope = vec![0; len];
    if URL_SAFE_NO_PAD.decode_slice(token, &mut envelope).ok()? != len || envelope[0] != VERSION {
        return None;
    }
    let key = cipher(seed, &envelope[1..SALT_END]);
    let nonce = Nonce::try_assume_unique_for_key(&envelope[SALT_END..HEADER_LEN]).ok()?;
    key.open_in_place(nonce, Aad::from(scope), &mut envelope[HEADER_LEN..])
        .ok()?
        .try_into()
        .ok()
}

fn cipher(seed: &hmac::Key, salt: &[u8]) -> LessSafeKey {
    let material = hmac::sign(seed, salt);
    let key = ring::aead::UnboundKey::new(&ring::aead::CHACHA20_POLY1305, material.as_ref())
        .expect("HMAC-SHA256 produces a 32-byte AEAD key");
    LessSafeKey::new(key)
}
