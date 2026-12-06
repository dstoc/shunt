//! Opaque continuation tokens for one execution's outstanding claims.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    aead::{Aad, LessSafeKey, Nonce},
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use uuid::Uuid;

use super::{Error, IssueList, Result};

const VERSION: u8 = 1;
const SALT_END: usize = 17;
const HEADER_LEN: usize = SALT_END + ring::aead::NONCE_LEN;
const RECORD_LEN: usize = 16;
const ENVELOPE_LEN: usize = HEADER_LEN + RECORD_LEN + ring::aead::MAX_TAG_LEN;
const TOKEN_LEN: usize = (ENVELOPE_LEN * 4).div_ceil(3);
const INVALID: Error = Error::Invalid("invalid claimed issue list cursor");

pub(super) struct ClaimCursor {
    aad: Vec<u8>,
}

impl ClaimCursor {
    pub(super) fn new(
        project: &str,
        run: &str,
        execution: Uuid,
        query: &IssueList,
    ) -> Result<Self> {
        // The token's version and purpose are tied to the derived key. Search
        // uses SQLite's default ASCII case folding. Page size is not a filter.
        let aad = serde_json::to_vec(&(
            project,
            run,
            execution,
            query.number,
            query.search.as_deref().map(str::to_ascii_lowercase),
            &query.state,
            query.workflow_revision,
        ))?;
        Ok(Self { aad })
    }

    pub(super) fn seal(&self, seed: &hmac::Key, after: i64, through: i64) -> Result<String> {
        let mut envelope = [0; ENVELOPE_LEN];
        envelope[0] = VERSION;
        // Both the per-token key salt and nonce come from the OS RNG.
        SystemRandom::new()
            .fill(&mut envelope[1..HEADER_LEN])
            .map_err(|_| Error::ClaimCursorUnavailable)?;
        let key = cipher(seed, &envelope[1..SALT_END]);
        let nonce = Nonce::try_assume_unique_for_key(&envelope[SALT_END..HEADER_LEN])
            .map_err(|_| Error::ClaimCursorUnavailable)?;
        let (body, tag) = envelope[HEADER_LEN..].split_at_mut(RECORD_LEN);
        body[..8].copy_from_slice(&after.to_be_bytes());
        body[8..].copy_from_slice(&through.to_be_bytes());
        let sealed = key
            .seal_in_place_separate_tag(nonce, Aad::from(&self.aad), body)
            .map_err(|_| Error::ClaimCursorUnavailable)?;
        tag.copy_from_slice(sealed.as_ref());
        Ok(URL_SAFE_NO_PAD.encode(envelope))
    }

    pub(super) fn open(&self, seed: &hmac::Key, token: &str) -> Result<(i64, i64)> {
        let mut envelope = [0; ENVELOPE_LEN];
        if token.len() != TOKEN_LEN
            || URL_SAFE_NO_PAD.decode_slice(token, &mut envelope).ok() != Some(ENVELOPE_LEN)
            || envelope[0] != VERSION
        {
            return Err(INVALID);
        }
        let key = cipher(seed, &envelope[1..SALT_END]);
        let nonce = Nonce::try_assume_unique_for_key(&envelope[SALT_END..HEADER_LEN])
            .map_err(|_| INVALID)?;
        let position = key
            .open_in_place(nonce, Aad::from(&self.aad), &mut envelope[HEADER_LEN..])
            .map_err(|_| INVALID)?;
        let after = i64::from_be_bytes(position[..8].try_into().map_err(|_| INVALID)?);
        let through = i64::from_be_bytes(position[8..].try_into().map_err(|_| INVALID)?);
        if after <= 0 || through <= after {
            return Err(INVALID);
        }
        Ok((after, through))
    }
}

fn cipher(seed: &hmac::Key, salt: &[u8]) -> LessSafeKey {
    let material = hmac::sign(seed, salt);
    let key = ring::aead::UnboundKey::new(&ring::aead::CHACHA20_POLY1305, material.as_ref())
        .expect("HMAC-SHA256 produces a 32-byte AEAD key");
    LessSafeKey::new(key)
}
