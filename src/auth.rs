//! Authenticate the fixed tracer identities and derive run-scoped bearer keys.

use anyhow::{Result, ensure};
use ring::{digest, hmac};
use uuid::Uuid;

pub struct Keys {
    seed: hmac::Key,
    user_tag: hmac::Tag,
    runner_tag: hmac::Tag,
}

impl Keys {
    pub fn new(seed: &str, user: &str, runner: &str) -> Result<Self> {
        let bytes = hex::decode(seed).map_err(|_| anyhow::anyhow!("server seed must be hex"))?;
        ensure!(
            bytes.len() == 32,
            "server seed must contain 32 random bytes"
        );
        ensure!(
            !user.is_empty()
                && !runner.is_empty()
                && user != runner
                && user != seed
                && runner != seed,
            "configure independent user, runner, and server credentials"
        );
        let seed = hmac::Key::new(hmac::HMAC_SHA256, &bytes);
        let user_tag = hmac::sign(&seed, user.as_bytes());
        let runner_tag = hmac::sign(&seed, runner.as_bytes());
        Ok(Self {
            seed,
            user_tag,
            runner_tag,
        })
    }

    pub fn user(&self, key: &str) -> bool {
        hmac::verify(&self.seed, key.as_bytes(), self.user_tag.as_ref()).is_ok()
    }

    pub fn runner(&self, key: &str) -> bool {
        hmac::verify(&self.seed, key.as_bytes(), self.runner_tag.as_ref()).is_ok()
    }

    fn input(id: Uuid) -> Vec<u8> {
        [b"shunt/run-key/v1\0".as_slice(), id.as_bytes()].concat()
    }

    pub fn issue(&self, id: Uuid) -> String {
        hex::encode(hmac::sign(&self.seed, &Self::input(id)).as_ref())
    }

    pub fn valid_run(&self, id: Uuid, bearer: &str) -> bool {
        hex::decode(bearer)
            .is_ok_and(|tag| hmac::verify(&self.seed, &Self::input(id), &tag).is_ok())
    }

    // Detect seed replacement before it can change the key for a live claim.
    pub fn fingerprint(&self) -> String {
        let tag = hmac::sign(&self.seed, b"shunt/seed-check/v1");
        hex::encode(digest::digest(&digest::SHA256, tag.as_ref()).as_ref())
    }
}
