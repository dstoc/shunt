//! Authenticate Shunt identities and derive run-scoped bearer keys.

use anyhow::{Result, ensure};
use ring::hmac;
use uuid::Uuid;

use crate::api_key::{EXTERNAL_PREFIX, RUN_PREFIX};

pub(crate) fn member_fingerprint(bearer: &str) -> Option<[u8; 32]> {
    let payload = bearer.strip_prefix(crate::api_key::Kind::Owner.prefix())?;
    if payload.len() != 64
        || !payload
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(b"shunt/member-fingerprint/v1\0");
    digest.update(bearer.as_bytes());
    digest.finish().as_ref().try_into().ok()
}

pub struct Keys {
    seed: hmac::Key,
    user_tag: hmac::Tag,
    bootstrap_fingerprint: Option<[u8; 32]>,
    #[cfg(test)]
    fixture_runner: Option<String>,
    #[cfg(test)]
    fixture_integration: Option<String>,
    fingerprint: String,
}

impl Keys {
    #[cfg(test)]
    pub fn new(seed: &str, user: &str, runner: &str, external: Option<&str>) -> Result<Self> {
        let mut keys = Self::server(seed, user)?;
        ensure!(
            !runner.is_empty() && runner != user && runner != seed,
            "invalid synthetic runner fixture"
        );
        keys.fixture_runner = Some(runner.into());
        if let Some(external) = external {
            ensure!(
                external
                    .strip_prefix(EXTERNAL_PREFIX)
                    .is_some_and(|tail| !tail.is_empty())
                    && external != user
                    && external != runner,
                "invalid synthetic integration fixture"
            );
            keys.fixture_integration = Some(external.into());
        }
        Ok(keys)
    }

    #[cfg(test)]
    pub(crate) fn fixture_integration(&self) -> Option<&str> {
        self.fixture_integration.as_deref()
    }

    pub fn server(seed: &str, user: &str) -> Result<Self> {
        let bytes = hex::decode(seed).map_err(|_| anyhow::anyhow!("server seed must be hex"))?;
        ensure!(
            bytes.len() == 32,
            "server seed must contain 32 random bytes"
        );
        ensure!(
            !user.is_empty() && user != seed,
            "configure independent user and server credentials"
        );
        let seed = hmac::Key::new(hmac::HMAC_SHA256, &bytes);
        let user_tag = hmac::sign(&seed, user.as_bytes());
        let check = hmac::sign(&seed, b"shunt/seed-check/v1");
        let fingerprint = hex::encode(ring::digest::digest(&ring::digest::SHA256, check.as_ref()));
        Ok(Self {
            seed,
            user_tag,
            bootstrap_fingerprint: member_fingerprint(user),
            #[cfg(test)]
            fixture_runner: None,
            #[cfg(test)]
            fixture_integration: None,
            fingerprint,
        })
    }

    pub fn user(&self, key: &str) -> bool {
        hmac::verify(&self.seed, key.as_bytes(), self.user_tag.as_ref()).is_ok()
    }

    pub(crate) fn bootstrap_fingerprint(&self, proof: &[u8; 32]) -> bool {
        self.bootstrap_fingerprint.as_ref() == Some(proof)
    }

    pub(crate) fn member_locator(&self, fingerprint: &[u8; 32]) -> hmac::Tag {
        let mut hmac = hmac::Context::with_key(&self.seed);
        hmac.update(b"shunt/member-locator/v1\0");
        hmac.update(fingerprint);
        hmac.sign()
    }

    #[cfg(test)]
    pub(crate) fn fixture_runner(&self) -> Option<&str> {
        self.fixture_runner.as_deref()
    }

    // The lookup tag can be indexed without putting the bearer in SQLite.
    // Authenticate the stable runner ID with the separate verifier as well.
    pub(crate) fn runner_locator(&self, bearer: &str) -> hmac::Tag {
        hmac::sign(
            &self.seed,
            &[b"shunt/runner-locator/v1\0".as_slice(), bearer.as_bytes()].concat(),
        )
    }

    fn runner_input(id: Uuid, generation: i64, bearer: &str) -> Vec<u8> {
        [
            b"shunt/runner-verifier/v2\0".as_slice(),
            id.as_bytes(),
            &generation.to_be_bytes(),
            bearer.as_bytes(),
        ]
        .concat()
    }

    pub(crate) fn runner_verifier(&self, id: Uuid, generation: i64, bearer: &str) -> hmac::Tag {
        hmac::sign(&self.seed, &Self::runner_input(id, generation, bearer))
    }

    pub(crate) fn valid_runner(
        &self,
        id: Uuid,
        generation: i64,
        bearer: &str,
        verifier: &[u8],
    ) -> bool {
        if !crate::runner_registration::valid_bearer(bearer) {
            #[cfg(not(test))]
            return false;
            #[cfg(test)]
            if self.fixture_runner.as_deref() != Some(bearer) {
                return false;
            }
        }
        hmac::verify(
            &self.seed,
            &Self::runner_input(id, generation, bearer),
            verifier,
        )
        .is_ok()
    }

    pub(crate) fn integration_locator(&self, bearer: &str) -> hmac::Tag {
        let mut hmac = hmac::Context::with_key(&self.seed);
        hmac.update(b"shunt/integration-locator/v1\0");
        hmac.update(bearer.as_bytes());
        hmac.sign()
    }

    fn integration_input(integration: Uuid, credential: Uuid, bearer: &str) -> Vec<u8> {
        [
            b"shunt/integration-verifier/v1\0".as_slice(),
            integration.as_bytes(),
            credential.as_bytes(),
            bearer.as_bytes(),
        ]
        .concat()
    }

    pub(crate) fn integration_verifier(
        &self,
        integration: Uuid,
        credential: Uuid,
        bearer: &str,
    ) -> hmac::Tag {
        hmac::sign(
            &self.seed,
            &Self::integration_input(integration, credential, bearer),
        )
    }

    pub(crate) fn valid_integration(
        &self,
        integration: Uuid,
        credential: Uuid,
        bearer: &str,
        verifier: &[u8],
    ) -> bool {
        let Some(payload) = bearer.strip_prefix(EXTERNAL_PREFIX) else {
            return false;
        };
        if payload.len() != 64
            || !payload
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            #[cfg(not(test))]
            return false;
            #[cfg(test)]
            if self.fixture_integration.as_deref() != Some(bearer) {
                return false;
            }
        }
        hmac::verify(
            &self.seed,
            &Self::integration_input(integration, credential, bearer),
            verifier,
        )
        .is_ok()
    }

    pub(crate) fn runner_activity_cursor_key(&self) -> hmac::Key {
        let tag = hmac::sign(&self.seed, b"shunt/private-runner-activity/v1");
        hmac::Key::new(hmac::HMAC_SHA256, tag.as_ref())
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
        let integration = Uuid::new_v4();
        let credential = Uuid::new_v4();
        let verifier = keys.integration_verifier(integration, credential, external);
        assert!(!keys.valid_integration(integration, credential, external, verifier.as_ref()));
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
        assert!(configured.valid_integration(integration, credential, external, verifier.as_ref()));
        assert!(!configured.valid_integration(
            integration,
            credential,
            "synthetic",
            verifier.as_ref()
        ));
        assert!(!configured.valid_integration(
            integration,
            credential,
            "ext_synthetic",
            verifier.as_ref()
        ));
        assert!(configured.valid_run(id, &run));
        assert!(!configured.valid_run(Uuid::new_v4(), &run));
        let payload = run.strip_prefix(RUN_PREFIX).unwrap();
        assert!(!configured.valid_run(id, payload));
        assert!(!configured.valid_run(id, &format!("{EXTERNAL_PREFIX}{payload}")));
        assert!(!configured.valid_run(id, external));
        assert!(!configured.valid_integration(integration, credential, &run, verifier.as_ref()));
    }
}
