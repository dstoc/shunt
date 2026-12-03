//! Authenticate the fixed tracer identities and derive run-scoped bearer keys.

use anyhow::{Result, ensure};
use ring::hmac;
use uuid::Uuid;

pub struct Keys {
    seed: hmac::Key,
    user_tag: hmac::Tag,
    runner_tag: hmac::Tag,
    external_tag: Option<hmac::Tag>,
    reviewer_tag: Option<hmac::Tag>,
    fingerprint: String,
}

impl Keys {
    pub fn new(seed: &str, user: &str, runner: &str, external: Option<&str>) -> Result<Self> {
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
        if let Some(key) = external {
            ensure!(
                key.strip_prefix("ext_").is_some_and(|s| !s.is_empty())
                    && key != user
                    && key != runner,
                "configure an independent external key with the ext_ prefix"
            );
        }
        let seed = hmac::Key::new(hmac::HMAC_SHA256, &bytes);
        let user_tag = hmac::sign(&seed, user.as_bytes());
        let runner_tag = hmac::sign(&seed, runner.as_bytes());
        let external_tag = external.map(|key| hmac::sign(&seed, key.as_bytes()));
        let check = hmac::sign(&seed, b"shunt/seed-check/v1");
        let fingerprint = hex::encode(ring::digest::digest(&ring::digest::SHA256, check.as_ref()));
        Ok(Self {
            seed,
            user_tag,
            runner_tag,
            external_tag,
            reviewer_tag: None,
            fingerprint,
        })
    }

    pub fn with_reviewer(mut self, reviewer: Option<&str>) -> Result<Self> {
        if let Some(key) = reviewer {
            ensure!(
                key.strip_prefix("review_").is_some_and(|s| !s.is_empty())
                    && !self.user(key)
                    && !self.runner(key)
                    && !self.external(key),
                "configure an independent reviewer key with the review_ prefix"
            );
            self.reviewer_tag = Some(hmac::sign(&self.seed, key.as_bytes()));
        }
        Ok(self)
    }

    pub fn reviewer(&self, key: &str) -> bool {
        self.reviewer_tag
            .as_ref()
            .is_some_and(|tag| hmac::verify(&self.seed, key.as_bytes(), tag.as_ref()).is_ok())
    }

    pub fn user(&self, key: &str) -> bool {
        hmac::verify(&self.seed, key.as_bytes(), self.user_tag.as_ref()).is_ok()
    }

    pub fn runner(&self, key: &str) -> bool {
        hmac::verify(&self.seed, key.as_bytes(), self.runner_tag.as_ref()).is_ok()
    }

    pub fn external(&self, key: &str) -> bool {
        self.external_tag
            .as_ref()
            .is_some_and(|tag| hmac::verify(&self.seed, key.as_bytes(), tag.as_ref()).is_ok())
    }

    fn input(id: Uuid) -> Vec<u8> {
        [b"shunt/run-key/v1\0".as_slice(), id.as_bytes()].concat()
    }

    pub fn issue(&self, id: Uuid) -> String {
        hex::encode(hmac::sign(&self.seed, &Self::input(id)).as_ref())
    }

    pub fn valid_run(&self, id: Uuid, bearer: &str) -> bool {
        bearer.len() == 64
            && bearer
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && hex::decode(bearer)
                .is_ok_and(|tag| hmac::verify(&self.seed, &Self::input(id), &tag).is_ok())
    }

    // Detect seed replacement before it can change the key for a live claim.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_key_is_optional_and_disjoint_from_other_roles_and_run_bearers() {
        let seed = "ab".repeat(32);
        let external = "ext_synthetic";
        let keys = Keys::new(&seed, "user", "runner", None).unwrap();
        let id = Uuid::new_v4();
        let run = keys.issue(id);
        assert!(!keys.external(external));
        for invalid in ["", "ext_", &seed, &run, "user", "runner"] {
            assert!(Keys::new(&seed, "user", "runner", Some(invalid)).is_err());
        }
        assert!(Keys::new(&seed, external, "runner", Some(external)).is_err());
        assert!(Keys::new(&seed, "user", external, Some(external)).is_err());
        let configured = Keys::new(&seed, "user", "runner", Some(external)).unwrap();
        assert!(configured.external(external));
        assert!(!configured.valid_run(id, external));
        assert!(!configured.external(&run));
    }
}
