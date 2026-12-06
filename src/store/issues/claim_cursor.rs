//! Opaque continuation tokens for one execution's outstanding claims.

use ring::hmac;
use uuid::Uuid;

use super::{Error, IssueList, Result, opaque_cursor};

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
        let mut record = [0; 16];
        record[..8].copy_from_slice(&after.to_be_bytes());
        record[8..].copy_from_slice(&through.to_be_bytes());
        opaque_cursor::seal(seed, &self.aad, record).ok_or(Error::ClaimCursorUnavailable)
    }

    pub(super) fn open(&self, seed: &hmac::Key, token: &str) -> Result<(i64, i64)> {
        let position = opaque_cursor::open::<16>(seed, &self.aad, token).ok_or(INVALID)?;
        let after = i64::from_be_bytes(position[..8].try_into().map_err(|_| INVALID)?);
        let through = i64::from_be_bytes(position[8..].try_into().map_err(|_| INVALID)?);
        if after <= 0 || through <= after {
            return Err(INVALID);
        }
        Ok((after, through))
    }
}
