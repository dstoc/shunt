//! Context mutation envelope. Scope and payload types are chosen by each caller.
use serde::{Deserialize, Serialize};

pub const PROMPT_BODY_LIMIT: usize = 8 * 1024;
pub const SKILL_MAX_FILES: usize = 16;
pub const SKILL_MAX_FILE_BYTES: usize = 64 * 1024;
pub const MAX_PATH_BYTES: usize = 240;
pub const REPO_SOURCE_LIMIT: usize = 1024;
pub const REPO_REF_LIMIT: usize = 256;
pub const ENV_NAME_LIMIT: usize = 128;
pub const ENV_VALUE_LIMIT: usize = 4 * 1024;
pub const NAME_LIMIT: usize = 128;
pub const SKILL_MAX_TOTAL_BYTES: usize = 128 * 1024;
// Allow six encoded bytes per decoded skill byte, plus bounded metadata.
pub const PUT_LIMIT: usize = 6 * SKILL_MAX_TOTAL_BYTES + 32 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Item<Scope, Payload> {
    pub scope: Scope,
    pub position: i64,
    pub name: String,
    pub payload: Payload,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Put<Item> {
    pub base_revision: i64,
    pub item: Item,
}
