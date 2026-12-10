//! Authenticated continuation tokens for ordinary, proposal and claim pages.
use super::{Error, Result, opaque_cursor};
use ring::hmac;

pub(super) struct Cursor {
    pub aad: Vec<u8>,
    pub claimed: bool,
}

impl Cursor {
    pub(super) fn seal(&self, seed: &hmac::Key, after: i64, through: i64) -> Result<String> {
        let mut record = [0; 16];
        record[..8].copy_from_slice(&after.to_be_bytes());
        record[8..].copy_from_slice(&through.to_be_bytes());
        opaque_cursor::seal(seed, &self.aad, record).ok_or(Error::ClaimCursorUnavailable)
    }

    pub(super) fn open(&self, seed: &hmac::Key, token: &str) -> Result<(i64, i64)> {
        let invalid = || {
            if self.claimed {
                Error::Invalid("invalid claimed issue list cursor")
            } else {
                Error::Invalid("issue list cursor outside this project or filter")
            }
        };
        let position = opaque_cursor::open::<16>(seed, &self.aad, token).ok_or_else(invalid)?;
        let after = i64::from_be_bytes(position[..8].try_into().map_err(|_| invalid())?);
        let through = i64::from_be_bytes(position[8..].try_into().map_err(|_| invalid())?);
        if after <= 0 || through <= after {
            return Err(invalid());
        }
        Ok((after, through))
    }
}
