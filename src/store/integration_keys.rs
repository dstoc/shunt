//! Credential lifecycle for independently named integrations. Never persist bearers.

use super::*;
use crate::integration_key::{
    Change, IntegrationPage, IntegrationSummary, KeyVersion, KeyView, Mutation, Operation,
    PAGE_LIMIT, Provisioned,
};
use ring::rand::{SecureRandom, SystemRandom};

#[cfg(test)]
pub(crate) const ACTOR: &str = "tracer";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Principal {
    pub(crate) integration: Uuid,
    pub(crate) credential: Uuid,
}

pub(crate) enum Proof<'a> {
    Bearer(&'a str),
    #[cfg(test)]
    Established(Principal),
}

fn canonical_uuid(id: &str) -> Result<Uuid> {
    let parsed = parse_id(id)?;
    if parsed.get_version_num() != 4
        || parsed.get_variant() != uuid::Variant::RFC4122
        || parsed.to_string() != id
    {
        return Err(Error::InvalidActivity);
    }
    Ok(parsed)
}

fn view_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(String, i64, String, Option<String>)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn view_from_parts(
    (id, generation, state_id, credential): (String, i64, String, Option<String>),
) -> Result<KeyView> {
    Ok(KeyView::new(
        canonical_uuid(&id)?,
        KeyVersion {
            generation,
            state_id: canonical_uuid(&state_id)?,
            credential_id: credential.as_deref().map(canonical_uuid).transpose()?,
        },
    ))
}

pub(super) fn valid_actor(actor: &str) -> bool {
    shunt_policy::valid_actor_name(actor)
}

fn current(db: &Connection, actor: &str) -> Result<Option<KeyView>> {
    db.query_row(
        "SELECT id,generation,state_id,credential_id FROM integration_key WHERE actor=?",
        [actor],
        view_from_row,
    )
    .optional()?
    .map(view_from_parts)
    .transpose()
}

pub(crate) fn actor_name(db: &Connection, integration: Uuid) -> Result<String> {
    db.query_row(
        "SELECT actor FROM integration_key WHERE id=?",
        [integration.to_string()],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::Missing)
}

pub(crate) fn integration_id(db: &Connection, actor: &str) -> Result<Uuid> {
    if !valid_actor(actor) {
        return Err(Error::Invalid("invalid external actor name"));
    }
    db.query_row(
        "SELECT id FROM integration_key WHERE actor=?",
        [actor],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .ok_or(Error::Missing)
    .and_then(|id| canonical_uuid(&id))
}

// Key rotations preserve the actor's grant version. Enrollment, revocation
// and restore each start a new authorization lifetime, including for an
// actor with no grant history.
pub(super) fn grant_binding(db: &Connection, integration: Uuid) -> Result<Uuid> {
    let state_id: String = db.query_row(
        "SELECT h.state_id FROM integration_key_history h JOIN activity a ON a.sequence=h.sequence
         WHERE h.integration_id=? AND a.kind IN (
            'integration_key_registered','integration_key_revoked','integration_key_restored_inactive'
         )
         ORDER BY h.generation DESC LIMIT 1",
        [integration.to_string()],
        |row| row.get(0),
    )?;
    canonical_uuid(&state_id)
}

fn create(tx: &Transaction<'_>, actor: &str) -> Result<KeyView> {
    let integration_id = Uuid::new_v4();
    let state_id = Uuid::new_v4();
    tx.execute(
        "INSERT INTO integration_key(id,actor,generation,state_id) VALUES(?,?,0,?)",
        params![integration_id.to_string(), actor, state_id.to_string()],
    )?;
    Ok(KeyView::new(
        integration_id,
        KeyVersion {
            generation: 0,
            state_id,
            credential_id: None,
        },
    ))
}

pub(super) fn active(db: &Connection, actor: &str) -> Result<Option<Principal>> {
    if restore::identity(db)?.is_some() {
        return Ok(None);
    }
    Ok(current(db, actor)?.and_then(|view| {
        view.version.credential_id.map(|credential| Principal {
            integration: view.integration_id,
            credential,
        })
    }))
}

pub(crate) fn authorize(db: &Connection, keys: &Keys, proof: Proof<'_>) -> Result<Principal> {
    if restore::identity(db)?.is_some() {
        return Err(Error::Unauthorized);
    }
    match proof {
        Proof::Bearer(value) => {
            let locator = keys.integration_locator(value);
            let (id, credential, verifier): (String, String, Vec<u8>) = db
                .query_row(
                    "SELECT id,credential_id,verifier FROM integration_key WHERE locator=?",
                    [locator.as_ref()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?
                .ok_or(Error::Unauthorized)?;
            let principal = Principal {
                integration: canonical_uuid(&id)?,
                credential: canonical_uuid(&credential)?,
            };
            if !keys.valid_integration(
                principal.integration,
                principal.credential,
                value,
                &verifier,
            ) {
                return Err(Error::Unauthorized);
            }
            Ok(principal)
        }
        #[cfg(test)]
        Proof::Established(principal) => {
            assert_current(db, principal)?;
            Ok(principal)
        }
    }
}

pub(super) fn assert_current(db: &Connection, principal: Principal) -> Result<()> {
    if restore::identity(db)?.is_some() {
        return Err(Error::Unauthorized);
    }
    let matching = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM integration_key WHERE id=? AND credential_id=?)",
        params![
            principal.integration.to_string(),
            principal.credential.to_string()
        ],
        |row| row.get::<_, bool>(0),
    )?;
    if matching {
        Ok(())
    } else {
        Err(Error::Unauthorized)
    }
}

impl Store {
    pub(crate) fn check_integration_key(&self, key: &str) -> Result<()> {
        authorize(&self.db, &self.keys, Proof::Bearer(key)).map(|_| ())
    }

    #[cfg(test)]
    pub(crate) fn check_integration_subscription(&self, principal: Principal) -> Result<()> {
        authorize(&self.db, &self.keys, Proof::Established(principal)).map(|_| ())
    }

    pub(crate) fn integration_list(
        &self,
        key: &str,
        after: Option<&str>,
    ) -> Result<IntegrationPage> {
        let tx = self.db.unchecked_transaction()?;
        execution_access::require_owner(&tx, &self.keys, key)?;
        if after.is_some_and(|actor| !valid_actor(actor)) {
            return Err(Error::Invalid("invalid integration list continuation"));
        }
        let accepting_keys = restore::identity(&tx)?.is_none();
        let mut statement = tx.prepare(
            "SELECT actor,id,credential_id IS NOT NULL FROM integration_key
             WHERE actor>?1 ORDER BY actor LIMIT ?2",
        )?;
        let mut rows = statement.query(params![after.unwrap_or(""), PAGE_LIMIT + 1])?;
        let mut items = Vec::with_capacity(PAGE_LIMIT);
        while items.len() < PAGE_LIMIT {
            let Some(row) = rows.next()? else { break };
            items.push(IntegrationSummary {
                actor: row.get(0)?,
                integration_id: canonical_uuid(&row.get::<_, String>(1)?)?,
                key_active: accepting_keys && row.get::<_, bool>(2)?,
            });
        }
        let next_after = if rows.next()?.is_some() {
            items.last().map(|item| item.actor.clone())
        } else {
            None
        };
        Ok(IntegrationPage { items, next_after })
    }

    pub(crate) fn integration_key(&self, key: &str, actor: &str) -> Result<KeyView> {
        execution_access::require_owner(&self.db, &self.keys, key)?;
        if !valid_actor(actor) {
            return Err(Error::Invalid("invalid external actor name"));
        }
        current(&self.db, actor)?.ok_or(Error::Missing)
    }

    #[cfg(test)]
    pub(crate) fn fixture_register_integration(&mut self, owner: &str) -> Result<String> {
        let expected = current(&self.db, ACTOR)?.map(|view| view.version);
        let Mutation::Provisioned(result) = self.change_integration_key(
            owner,
            ACTOR,
            Change {
                expected,
                operation: Operation::Register,
            },
        )?
        else {
            return Err(Error::InvalidActivity);
        };
        Ok(result.bearer)
    }

    pub(crate) fn change_integration_key(
        &mut self,
        key: &str,
        actor: &str,
        update: Change,
    ) -> Result<Mutation> {
        if !valid_actor(actor) {
            return Err(Error::Invalid("invalid external actor name"));
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        execution_access::require_owner(&tx, &self.keys, key)?;
        restore::allow_work(&tx)?;
        let status = match current(&tx, actor)? {
            Some(status) if Some(status.version) == update.expected => status,
            None if update.expected.is_none() && update.operation == Operation::Register => {
                create(&tx, actor)?
            }
            _ => return Err(Error::Conflict("stale integration key revision")),
        };
        let active = status.version.credential_id.is_some();
        let result = match update.operation {
            Operation::Revoke if !active => Mutation::Status(status),
            Operation::Revoke => {
                let status = persist_version(&tx, status, None, "integration_key_revoked", "user")?;
                external_project_grants::retire(&tx, status.integration_id, "user")?;
                Mutation::Status(status)
            }
            operation => {
                let registering = operation == Operation::Register;
                if registering == active {
                    return Err(Error::Conflict(
                        "incorrect integration key operation for current state",
                    ));
                }
                let mut secret = [0; 32];
                SystemRandom::new()
                    .fill(&mut secret)
                    .map_err(|_| Error::InvalidActivity)?;
                let bearer = format!("{}{}", crate::api_key::EXTERNAL_PREFIX, hex::encode(secret));
                let kind = if registering {
                    "integration_key_registered"
                } else {
                    "integration_key_rotated"
                };
                let view = persist(&tx, &self.keys, status, &bearer, kind)?;
                Mutation::Provisioned(Provisioned { view, bearer })
            }
        };
        tx.commit()?;
        Ok(result)
    }
}

struct CredentialData {
    id: Uuid,
    locator: ring::hmac::Tag,
    verifier: ring::hmac::Tag,
}

fn persist(
    tx: &Transaction<'_>,
    keys: &Keys,
    view: KeyView,
    bearer: &str,
    kind: &'static str,
) -> Result<KeyView> {
    let id = Uuid::new_v4();
    let credential = CredentialData {
        id,
        locator: keys.integration_locator(bearer),
        verifier: keys.integration_verifier(view.integration_id, id, bearer),
    };
    persist_version(tx, view, Some(credential), kind, "user")
}

fn persist_version(
    tx: &Transaction<'_>,
    view: KeyView,
    credential: Option<CredentialData>,
    kind: &'static str,
    actor: &'static str,
) -> Result<KeyView> {
    let generation = view
        .version
        .generation
        .checked_add(1)
        .ok_or(Error::InvalidActivity)?;
    let sequence = activity::record_instance_event(tx, kind, actor)?;
    let credential_id = credential.as_ref().map(|c| c.id.to_string());
    let state_id = Uuid::new_v4();
    tx.execute(
        "INSERT INTO integration_key_history(integration_id,generation,sequence,state_id,credential_id) VALUES(?,?,?,?,?)",
        params![view.integration_id.to_string(), generation, sequence, state_id.to_string(), credential_id],
    )?;
    tx.execute(
        "UPDATE integration_key SET generation=?,state_id=?,credential_id=?,locator=?,verifier=? WHERE id=?",
        params![generation, state_id.to_string(), credential_id,
            credential.as_ref().map(|c| c.locator.as_ref()), credential.as_ref().map(|c| c.verifier.as_ref()),
            view.integration_id.to_string()],
    )?;
    Ok(KeyView::new(
        view.integration_id,
        KeyVersion {
            generation,
            state_id,
            credential_id: credential.map(|c| c.id),
        },
    ))
}

pub(crate) fn retire_for_restore(tx: &Transaction<'_>) -> Result<()> {
    // Even an inactive actor gets a new history version so a prior snapshot's
    // observed state cannot be reused on either side of a restore.
    let mut after = String::new();
    loop {
        let next = tx.query_row(
            "SELECT actor,id,generation,state_id,credential_id FROM integration_key WHERE actor>? ORDER BY actor LIMIT 1",
            [&after],
            |row| Ok((row.get::<_, String>(0)?, (row.get::<_, String>(1)?, row.get(2)?, row.get(3)?, row.get(4)?))),
        ).optional()?;
        let Some((actor, view)) = next else { break };
        let view = view_from_parts(view)?;
        persist_version(
            tx,
            view,
            None,
            "integration_key_restored_inactive",
            "server",
        )?;
        external_project_grants::retire(tx, view.integration_id, "server")?;
        after = actor;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn provision_fixture(tx: &Transaction<'_>, keys: &Keys, bearer: &str) -> Result<()> {
    if current(tx, ACTOR)?.is_none() && restore::identity(tx)?.is_none() {
        let view = create(tx, ACTOR)?;
        persist(tx, keys, view, bearer, "integration_key_registered")?;
    }
    Ok(())
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let mut rows =
        db.prepare("SELECT id,actor,state_id,credential_id,locator,verifier FROM integration_key")?;
    let held = restore::identity(db)?.is_some();
    let mut rows = rows.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let actor: String = row.get(1)?;
        let state: String = row.get(2)?;
        let credential: Option<String> = row.get(3)?;
        let locator: Option<Vec<u8>> = row.get(4)?;
        let verifier: Option<Vec<u8>> = row.get(5)?;
        anyhow::ensure!(
            canonical_uuid(&id).is_ok()
                && canonical_uuid(&state).is_ok()
                && valid_actor(&actor)
                && credential
                    .as_deref()
                    .is_none_or(|id| canonical_uuid(id).is_ok())
                && (credential.is_some() == verifier.is_some())
                && (credential.is_some() == locator.is_some())
                && verifier.as_ref().is_none_or(|v| v.len() == 32)
                && locator.as_ref().is_none_or(|v| v.len() == 32)
                && (!held || verifier.is_none()),
            "invalid integration key state"
        );
    }
    let invalid: bool = db.query_row(
        "WITH history AS (
           SELECT h.*,a.kind,a.valid_subject,
                  row_number() OVER generations AS ordinal,
                  lag(h.sequence) OVER generations AS prev_sequence,
                  lag(h.credential_id) OVER generations AS prev_credential
           FROM integration_key_history h LEFT JOIN activity a USING(sequence)
           WINDOW generations AS (PARTITION BY h.integration_id ORDER BY h.generation)
         )
         SELECT EXISTS(SELECT 1 FROM history WHERE generation<>ordinal
                      OR sequence<=prev_sequence OR valid_subject IS NOT 1
                      OR kind NOT IN ('integration_key_registered','integration_key_rotated','integration_key_revoked','integration_key_restored_inactive')
                      OR (kind='integration_key_restored_inactive' AND credential_id IS NOT NULL)
                      OR (kind<>'integration_key_restored_inactive' AND (
                         kind<>CASE WHEN credential_id IS NULL THEN 'integration_key_revoked'
                                    WHEN prev_credential IS NULL THEN 'integration_key_registered'
                                    ELSE 'integration_key_rotated' END
                         OR (credential_id IS NULL AND prev_credential IS NULL))))
            OR EXISTS(SELECT 1 FROM activity a LEFT JOIN history h USING(sequence)
                      WHERE a.kind IN ('integration_key_registered','integration_key_rotated','integration_key_revoked','integration_key_restored_inactive')
                        AND h.generation IS NULL)
            OR EXISTS(SELECT 1 FROM integration_key i
                      WHERE i.generation=0
                         OR i.generation IS NOT (SELECT max(generation) FROM history WHERE integration_id=i.id)
                         OR i.credential_id IS NOT (SELECT credential_id FROM history WHERE integration_id=i.id AND generation=i.generation)
                         OR i.state_id IS NOT (SELECT state_id FROM history WHERE integration_id=i.id AND generation=i.generation))
            OR EXISTS(SELECT 1 FROM activity a
                      LEFT JOIN history h ON h.credential_id=a.external_credential_id
                      LEFT JOIN integration_key i ON i.id=h.integration_id
                      LEFT JOIN history following ON following.integration_id=h.integration_id AND following.generation=h.generation+1
                      WHERE (a.kind IN ('issue_transitioned','comment_added','artifact_published','issue_edited','issue_labels_added','issue_labels_removed',
                             'blocking_relations_added','blocking_relations_removed','duplicate_changed','parent_changed',
                             'issue_manually_parked','issue_manual_park_cleared','issue_retry_resumed')
                                AND substr(a.actor,1,9)='external:')<>(a.external_credential_id IS NOT NULL)
                         OR (a.external_credential_id IS NOT NULL AND (
                              a.actor IS NOT ('external:'||i.actor)
                              OR h.sequence IS NULL OR h.sequence>=a.sequence OR following.sequence<=a.sequence)))",
        [], |r| r.get(0),
    )?;
    anyhow::ensure!(!invalid, "invalid integration credential history");
    let mut query = db.prepare("SELECT state_id,credential_id FROM integration_key_history")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let state_id: String = row.get(0)?;
        let credential: Option<String> = row.get(1)?;
        anyhow::ensure!(
            canonical_uuid(&state_id).is_ok()
                && credential
                    .as_deref()
                    .is_none_or(|id| canonical_uuid(id).is_ok()),
            "invalid credential incarnation"
        );
    }
    Ok(())
}
