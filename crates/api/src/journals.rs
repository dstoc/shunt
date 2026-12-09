//! Project-state journal HTTP writes. State selection and authorization remain server-side.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const JOURNAL_ENTRY_LIMIT: usize = 8 * 1024;
pub const JOURNAL_BODY_LIMIT: usize = 64 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Append {
    pub request_id: Uuid,
    pub entry: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rewrite {
    pub request_id: Uuid,
    pub base_version: i64,
    pub body: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalWriteReceipt {
    pub project_id: String,
    pub state_id: Uuid,
    pub version: i64,
    pub activity_sequence: i64,
    pub request_id: Uuid,
}

pub fn validate_journal_entry(entry: &str) -> Result<(), &'static str> {
    if entry.contains('\0') || entry.trim().is_empty() || entry.len() > JOURNAL_ENTRY_LIMIT {
        return Err("expected nonblank journal entry of at most 8192 bytes");
    }
    Ok(())
}

pub fn validate_journal_rewrite_body(body: &str, base_version: i64) -> Result<(), &'static str> {
    if body.contains('\0') || body.len() > JOURNAL_BODY_LIMIT {
        return Err("journal body exceeds 65536 bytes or contains NUL");
    }
    if base_version == 0 && body.trim().is_empty() {
        return Err("initial journal rewrite requires nonblank text");
    }
    if base_version > 0 && !body.is_empty() && body.trim().is_empty() {
        return Err("journal rewrite body must be empty or nonblank");
    }
    Ok(())
}
