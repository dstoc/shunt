//! Private tokens for complete qualified snapshots and returned replay positions.

use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use external_project_grants::ProjectGrant;
use ring::{
    aead::{Aad, Nonce},
    rand::{SecureRandom, SystemRandom},
};

const VERSION: u8 = 1;
const SALT_END: usize = 1 + 16;
const HEADER_LEN: usize = SALT_END + ring::aead::NONCE_LEN;
const RECORD_LEN: usize = 33;
const ENVELOPE_LEN: usize = HEADER_LEN + RECORD_LEN + ring::aead::MAX_TAG_LEN;
pub(crate) const TOKEN_LEN: usize = (ENVELOPE_LEN * 4).div_ceil(3);
const INVALID: Error = Error::Invalid("invalid qualified actor resume token");

impl Store {
    pub(crate) fn seal_qualified_actor_resume(
        &mut self,
        key: &str,
        actor: &str,
        project: &str,
        position: &QualifiedActorPosition,
    ) -> Result<String> {
        let tx = self.db.transaction()?;
        let scope = authorized_scope(&tx, &self.keys, key, actor, project)?;
        if position.project != project
            || position.grant_id != scope.grant.grant_id
            || position.principal != scope.principal
        {
            return Err(Error::Unauthorized);
        }
        validate_position(&tx, &scope, actor, position)?;
        let token = seal(
            &self.keys,
            watch_associated_data(&scope, project, actor, position.issue)?,
            record(position),
        )?;
        tx.commit()?;
        Ok(token)
    }

    pub(crate) fn open_qualified_actor_resume(
        &mut self,
        key: &str,
        actor: &str,
        project: &str,
        token: &str,
    ) -> Result<QualifiedActorPosition> {
        self.open_qualified_actor_resume_scoped(key, actor, project, None, token)
    }

    pub(crate) fn open_qualified_actor_resume_scoped(
        &mut self,
        key: &str,
        actor: &str,
        project: &str,
        issue: Option<Uuid>,
        token: &str,
    ) -> Result<QualifiedActorPosition> {
        let tx = self.db.transaction()?;
        let scope = authorized_scope(&tx, &self.keys, key, actor, project)?;
        let mut envelope = [0; ENVELOPE_LEN];
        if token.len() != TOKEN_LEN
            || URL_SAFE_NO_PAD.decode_slice(token, &mut envelope).ok() != Some(ENVELOPE_LEN)
            || envelope[0] != VERSION
        {
            return Err(INVALID);
        }
        let nonce = Nonce::try_assume_unique_for_key(&envelope[SALT_END..HEADER_LEN])
            .map_err(|_| INVALID)?;
        let cipher = self.keys.qualified_resume_key(&envelope[1..SALT_END]);
        let plaintext = cipher
            .open_in_place(
                nonce,
                watch_associated_data(&scope, project, actor, issue)?,
                &mut envelope[HEADER_LEN..],
            )
            .map_err(|_| INVALID)?;
        let position = decode_record(
            plaintext,
            project,
            scope.grant.grant_id,
            scope.principal,
            issue,
        )?;
        validate_position(&tx, &scope, actor, &position)?;
        tx.commit()?;
        Ok(position)
    }
}

fn authorized_scope(
    db: &Connection,
    keys: &Keys,
    key: &str,
    actor: &str,
    project: &str,
) -> Result<ProjectGrant> {
    external_project_grants::explicit_grant(db, keys, key, actor, project)?
        .ok_or(Error::Unauthorized)
}

fn associated_data(scope: &ProjectGrant, project: &str, actor: &str) -> Result<Aad<Vec<u8>>> {
    let mut data = Vec::new();
    data.extend_from_slice(b"shunt/qualified-actor-resume/unfiltered\0");
    data.push(VERSION);
    data.extend_from_slice(scope.grant.key_audit_id.as_bytes());
    data.extend_from_slice(scope.grant.grant_id.as_bytes());
    data.extend_from_slice(scope.principal.credential.as_bytes());
    for field in [project, actor] {
        data.push(u8::try_from(field.len()).map_err(|_| INVALID)?);
        data.extend_from_slice(field.as_bytes());
    }
    Ok(Aad::from(data))
}

fn watch_associated_data(
    scope: &ProjectGrant,
    project: &str,
    actor: &str,
    issue: Option<Uuid>,
) -> Result<Aad<Vec<u8>>> {
    let queue = associated_data(scope, project, actor)?;
    let Some(issue) = issue else {
        return Ok(queue);
    };
    let mut data = queue.as_ref().to_vec();
    data.extend_from_slice(b"/issue/");
    data.extend_from_slice(issue.as_bytes());
    Ok(Aad::from(data))
}

fn seal(keys: &Keys, aad: Aad<Vec<u8>>, record: [u8; RECORD_LEN]) -> Result<String> {
    let mut envelope = [0; ENVELOPE_LEN];
    envelope[0] = VERSION;
    // Each seal draws a 128-bit key salt and an independent 96-bit nonce
    // from the OS RNG. Reuse under the same derived key would require a
    // repeated salt/nonce pair (or a cryptographic key collision). Restarts
    // and restores therefore need no persisted nonce counter.
    SystemRandom::new()
        .fill(&mut envelope[1..HEADER_LEN])
        .map_err(|_| Error::InvalidActivity)?;
    let cipher = keys.qualified_resume_key(&envelope[1..SALT_END]);
    let nonce = Nonce::try_assume_unique_for_key(&envelope[SALT_END..HEADER_LEN])
        .map_err(|_| Error::InvalidActivity)?;
    let (body, tag) = envelope[HEADER_LEN..].split_at_mut(RECORD_LEN);
    body.copy_from_slice(&record);
    let sealed = cipher
        .seal_in_place_separate_tag(nonce, aad, body)
        .map_err(|_| Error::InvalidActivity)?;
    tag.copy_from_slice(sealed.as_ref());
    Ok(URL_SAFE_NO_PAD.encode(envelope))
}

fn record(position: &QualifiedActorPosition) -> [u8; RECORD_LEN] {
    let mut record = [0; RECORD_LEN];
    record[..8].copy_from_slice(&position.snapshot.to_be_bytes());
    if let Some(last) = &position.last {
        record[8..16].copy_from_slice(&last.sequence.to_be_bytes());
        record[16] = 1;
        if let Some(issue) = last.related_issue {
            record[16] = 2;
            record[17..].copy_from_slice(issue.as_bytes());
        }
    }
    record
}

fn decode_record(
    bytes: &[u8],
    project: &str,
    grant_id: Uuid,
    principal: integration_keys::Principal,
    watch_issue: Option<Uuid>,
) -> Result<QualifiedActorPosition> {
    let bytes: &[u8; RECORD_LEN] = bytes.try_into().map_err(|_| INVALID)?;
    let snapshot = i64::from_be_bytes(bytes[..8].try_into().map_err(|_| INVALID)?);
    let sequence = i64::from_be_bytes(bytes[8..16].try_into().map_err(|_| INVALID)?);
    let issue = Uuid::from_slice(&bytes[17..]).map_err(|_| INVALID)?;
    let last = match bytes[16] {
        0 if sequence == 0 && issue.is_nil() => None,
        1 if issue.is_nil() => Some(QualifiedEventKey {
            sequence,
            related_issue: None,
        }),
        2 if !issue.is_nil() => Some(QualifiedEventKey {
            sequence,
            related_issue: Some(issue),
        }),
        _ => return Err(INVALID),
    };
    Ok(QualifiedActorPosition {
        project: project.to_owned(),
        grant_id,
        principal,
        snapshot,
        issue: watch_issue,
        last,
    })
}

fn validate_position(
    db: &Transaction<'_>,
    scope: &ProjectGrant,
    actor: &str,
    position: &QualifiedActorPosition,
) -> Result<()> {
    if let Some(issue) = position.issue {
        transitions::current_integration_route(
            db,
            issue,
            &position.project,
            actor,
            position.grant_id,
        )?;
    }
    let high_water = activity::high_water(db)?;
    if position.snapshot < scope.replay_floor || position.snapshot > high_water {
        return Err(INVALID);
    }
    let Some(last) = &position.last else {
        return Ok(());
    };
    if last.sequence <= position.snapshot || last.sequence > high_water {
        return Err(INVALID);
    }
    let grant_id = position.grant_id.to_string();
    let exists: bool = if let Some(issue) = last.related_issue {
        if position.issue.is_some_and(|watch| watch != issue) {
            return Err(INVALID);
        }
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM actor_route_activity a JOIN activity_related r
                 ON (r.issue_id,r.sequence)=(a.issue_id,a.sequence)
                 WHERE (a.issue_id,a.sequence,a.project_id,a.grant_id)=(?1,?2,?3,?4) AND a.related=1)",
            params![issue.to_string(), last.sequence, position.project, grant_id],
            |row| row.get(0),
        )?
    } else {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM actor_route_activity a JOIN activity e
                 ON (e.issue_id,e.sequence)=(a.issue_id,a.sequence)
                 WHERE (a.sequence,a.project_id,a.grant_id)=(?1,?2,?3) AND a.related=0
                 AND (?4 IS NULL OR a.issue_id=?4))",
            params![
                last.sequence,
                position.project,
                grant_id,
                position.issue.map(|issue| issue.to_string())
            ],
            |row| row.get(0),
        )?
    };
    if exists { Ok(()) } else { Err(INVALID) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use external_project_grants::GrantRequest;

    #[test]
    fn qualified_resume_envelope_is_canonical_opaque_and_bound_to_live_scope() -> anyhow::Result<()>
    {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        for project in ["ops", "peer"] {
            store.owner_create_project(
                "test-user",
                crate::project_pause::CreateProject {
                    id: project.into(),
                    name: project.into(),
                    workflow_id: definitions::STARTER_WORKFLOW,
                    workflow_revision: WORKFLOW_REVISION,
                },
            )?;
        }
        store.fixture_set_external_project_grant("test-user", 0, GrantRequest::All)?;
        let position = store
            .qualified_actor_snapshot("sk-she-test", "tracer", "ops", false)?
            .position;
        let token = store.seal_qualified_actor_resume("sk-she-test", "tracer", "ops", &position)?;
        assert_eq!(token.len(), TOKEN_LEN);
        assert_ne!(
            token,
            store.seal_qualified_actor_resume("sk-she-test", "tracer", "ops", &position)?
        );
        let bytes = URL_SAFE_NO_PAD.decode(&token)?;
        assert_eq!(bytes.len(), ENVELOPE_LEN);
        assert!(
            !bytes
                .windows(RECORD_LEN)
                .any(|window| window == record(&position))
        );

        let open = |store: &mut Store, token: &str| {
            store.open_qualified_actor_resume("sk-she-test", "tracer", "ops", token)
        };
        assert!(open(&mut store, &token)? == position);
        for offset in [0, 1, SALT_END, HEADER_LEN, ENVELOPE_LEN - 1] {
            let mut changed = bytes.clone();
            changed[offset] ^= 1;
            assert!(matches!(
                open(&mut store, &URL_SAFE_NO_PAD.encode(changed)),
                Err(Error::Invalid(_))
            ));
        }
        for malformed in [
            &token[..TOKEN_LEN - 1],
            &format!("{token}="),
            &"!".repeat(TOKEN_LEN),
        ] {
            assert!(matches!(
                open(&mut store, malformed),
                Err(Error::Invalid(_))
            ));
        }
        assert!(matches!(
            store.open_qualified_actor_resume("sk-she-test", "tracer", "peer", &token),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            store.open_qualified_actor_resume("sk-she-test", "tracer", "default", &token),
            Err(Error::Invalid(_))
        ));
        for (key, actor, project) in [
            ("test-user", "tracer", "ops"),
            ("sk-she-test", "other", "ops"),
        ] {
            assert!(matches!(
                store.open_qualified_actor_resume(key, actor, project, &token),
                Err(Error::Unauthorized)
            ));
        }

        let scope = authorized_scope(&store.db, &store.keys, "sk-she-test", "tracer", "ops")?;
        let mut wrong_audit =
            authorized_scope(&store.db, &store.keys, "sk-she-test", "tracer", "ops")?;
        wrong_audit.grant.key_audit_id = Uuid::new_v4();
        let mut wrong_filter = associated_data(&scope, "ops", "tracer")?.as_ref().to_vec();
        wrong_filter[b"shunt/qualified-actor-resume/".len()] ^= 1;
        for aad in [
            associated_data(&wrong_audit, "ops", "tracer")?,
            associated_data(&scope, "ops", "other")?,
            Aad::from(wrong_filter),
        ] {
            let wrong_scope = seal(&store.keys, aad, record(&position))?;
            assert!(matches!(
                open(&mut store, &wrong_scope),
                Err(Error::Invalid(_))
            ));
        }

        let mut records = Vec::new();
        let mut malformed_tag = record(&position);
        malformed_tag[16] = 3;
        records.push(malformed_tag);
        let mut incomplete_related = record(&position);
        incomplete_related[16] = 2;
        records.push(incomplete_related);
        let mut future_snapshot = record(&position);
        future_snapshot[..8].copy_from_slice(&(position.snapshot + 1).to_be_bytes());
        records.push(future_snapshot);
        let mut before_floor = record(&position);
        before_floor[..8].copy_from_slice(&(scope.replay_floor - 1).to_be_bytes());
        records.push(before_floor);
        let mut overlapping = record(&position);
        overlapping[8..16].copy_from_slice(&position.snapshot.to_be_bytes());
        overlapping[16] = 1;
        records.push(overlapping);
        for malformed in records {
            let token = seal(
                &store.keys,
                associated_data(&scope, "ops", "tracer")?,
                malformed,
            )?;
            assert!(matches!(open(&mut store, &token), Err(Error::Invalid(_))));
        }
        store.db.execute(
            "INSERT INTO activity(kind,actor) VALUES('journal_updated','user')",
            [],
        )?;
        let unrelated = activity::high_water(&store.db)?;
        let mut wrong_anchor = record(&position);
        wrong_anchor[8..16].copy_from_slice(&unrelated.to_be_bytes());
        wrong_anchor[16] = 1;
        let token = seal(
            &store.keys,
            associated_data(&scope, "ops", "tracer")?,
            wrong_anchor,
        )?;
        assert!(matches!(open(&mut store, &token), Err(Error::Invalid(_))));
        Ok(())
    }
}
