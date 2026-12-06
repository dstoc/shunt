//! Authenticate the fixed tracer identities and derive run-scoped bearer keys.

use anyhow::{Result, ensure};
use ring::hmac;
use uuid::Uuid;

use crate::api_key::{EXTERNAL_PREFIX, RUN_PREFIX};

pub struct Keys {
    seed: hmac::Key,
    user_tag: hmac::Tag,
    runner_tag: hmac::Tag,
    external_tag: Option<hmac::Tag>,
    external_audit_id: Option<Uuid>,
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
                key.strip_prefix(EXTERNAL_PREFIX)
                    .is_some_and(|s| !s.is_empty())
                    && key != user
                    && key != runner,
                "configure an independent external key with the {EXTERNAL_PREFIX} prefix"
            );
        }
        let seed = hmac::Key::new(hmac::HMAC_SHA256, &bytes);
        let user_tag = hmac::sign(&seed, user.as_bytes());
        let runner_tag = hmac::sign(&seed, runner.as_bytes());
        let external_tag = external.map(|key| hmac::sign(&seed, key.as_bytes()));
        let external_audit_id = external.map(|key| {
            let mut audit = hmac::Context::with_key(&seed);
            audit.update(b"shunt/external-audit-id/v1\0");
            audit.update(key.as_bytes());
            let tag = audit.sign();
            let mut id = [0; 16];
            id.copy_from_slice(&tag.as_ref()[..16]);
            uuid::Builder::from_custom_bytes(id).into_uuid()
        });
        let check = hmac::sign(&seed, b"shunt/seed-check/v1");
        let fingerprint = hex::encode(ring::digest::digest(&ring::digest::SHA256, check.as_ref()));
        Ok(Self {
            seed,
            user_tag,
            runner_tag,
            external_tag,
            external_audit_id,
            fingerprint,
        })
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

    pub(crate) fn external_audit_id(&self) -> Option<Uuid> {
        self.external_audit_id
    }

    pub(crate) fn qualified_resume_key(&self, salt: &[u8]) -> ring::aead::LessSafeKey {
        let mut derivation = hmac::Context::with_key(&self.seed);
        derivation.update(b"shunt/qualified-actor-resume/aead/v1\0");
        derivation.update(salt);
        let tag = derivation.sign();
        let key = ring::aead::UnboundKey::new(&ring::aead::CHACHA20_POLY1305, tag.as_ref())
            .expect("HMAC-SHA256 produces a 32-byte AEAD key");
        ring::aead::LessSafeKey::new(key)
    }

    pub(crate) fn claim_list_cursor_seed(&self) -> hmac::Key {
        let tag = hmac::sign(&self.seed, b"shunt/claim-list-cursor/aead/v1\0");
        hmac::Key::new(hmac::HMAC_SHA256, tag.as_ref())
    }

    fn input(id: Uuid) -> Vec<u8> {
        [b"shunt/run-key/v1\0".as_slice(), id.as_bytes()].concat()
    }

    pub fn issue(&self, id: Uuid) -> String {
        format!(
            "{RUN_PREFIX}{}",
            hex::encode(hmac::sign(&self.seed, &Self::input(id)).as_ref())
        )
    }

    pub fn valid_run(&self, id: Uuid, bearer: &str) -> bool {
        let Some(bearer) = bearer.strip_prefix(RUN_PREFIX) else {
            return false;
        };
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
        let external = "sk-she-synthetic";
        let keys = Keys::new(&seed, "user", "runner", None).unwrap();
        let id = Uuid::new_v4();
        let run = keys.issue(id);
        assert!(!keys.external(external));
        for invalid in [
            "",
            EXTERNAL_PREFIX,
            "ext_fixture",
            &seed,
            &run,
            "user",
            "runner",
        ] {
            assert!(Keys::new(&seed, "user", "runner", Some(invalid)).is_err());
        }
        assert!(Keys::new(&seed, external, "runner", Some(external)).is_err());
        assert!(Keys::new(&seed, "user", external, Some(external)).is_err());
        let configured = Keys::new(&seed, "user", "runner", Some(external)).unwrap();
        assert!(configured.external(external));
        assert!(!configured.external("synthetic"));
        assert!(!configured.external("ext_synthetic"));
        assert!(configured.valid_run(id, &run));
        assert!(!configured.valid_run(Uuid::new_v4(), &run));
        let payload = run.strip_prefix(RUN_PREFIX).unwrap();
        assert!(!configured.valid_run(id, payload));
        assert!(!configured.valid_run(id, &format!("{EXTERNAL_PREFIX}{payload}")));
        assert!(!configured.valid_run(id, external));
        assert!(!configured.external(&run));
    }
}
