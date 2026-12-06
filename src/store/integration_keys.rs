//! Credential lifecycle for the configured integration. Never persist bearer values.

use super::*;
use crate::integration_key::{Change, KeyVersion, KeyView, Mutation, Provisioned};
use ring::rand::{SecureRandom, SystemRandom};

pub(crate) const ACTOR: &str = "tracer";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Principal {
    pub(crate) integration: Uuid,
    pub(crate) credential: Uuid,
}

pub(crate) enum Proof<'a> {
    Bearer(&'a str),
    Established(Principal),
}

struct Current {
    view: KeyView,
    verifier: Option<Vec<u8>>,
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

fn current(db: &Connection) -> Result<Current> {
    let (id, generation, state_id, credential, verifier) = db.query_row(
        "SELECT id,generation,state_id,credential_id,verifier FROM integration_key WHERE singleton=1",
        [],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get(4)?,
            ))
        },
    )?;
    Ok(Current {
        view: KeyView {
            integration_id: canonical_uuid(&id)?,
            version: KeyVersion {
                generation,
                state_id: canonical_uuid(&state_id)?,
                credential_id: credential.as_deref().map(canonical_uuid).transpose()?,
            },
        },
        verifier,
    })
}

pub(crate) fn seed(tx: &Transaction<'_>) -> Result<()> {
    tx.execute(
        "INSERT INTO integration_key(singleton,id,generation,state_id) VALUES(1,?,0,?)",
        params![Uuid::new_v4().to_string(), Uuid::new_v4().to_string()],
    )?;
    Ok(())
}

// Scheduler and authentication agree on the one active integration identity.
pub(super) fn active(db: &Connection) -> Result<Option<Principal>> {
    if restore::identity(db)?.is_some() {
        return Ok(None);
    }
    let status = current(db)?.view;
    Ok(status.version.credential_id.map(|credential| Principal {
        integration: status.integration_id,
        credential,
    }))
}

pub(crate) fn authorize(db: &Connection, keys: &Keys, proof: Proof<'_>) -> Result<Principal> {
    let status = current(db)?;
    let principal = Principal {
        integration: status.view.integration_id,
        credential: status
            .view
            .version
            .credential_id
            .ok_or(Error::Unauthorized)?,
    };
    if restore::identity(db)?.is_some() {
        return Err(Error::Unauthorized);
    }
    let valid = match proof {
        Proof::Bearer(value) => status.verifier.as_deref().is_some_and(|verifier| {
            keys.valid_integration(principal.integration, principal.credential, value, verifier)
        }),
        Proof::Established(established) => established == principal,
    };
    if valid {
        Ok(principal)
    } else {
        Err(Error::Unauthorized)
    }
}

impl Store {
    pub(crate) fn check_integration_subscription(&self, principal: Principal) -> Result<()> {
        authorize(&self.db, &self.keys, Proof::Established(principal)).map(|_| ())
    }

    pub(crate) fn integration_key(&self, key: &str) -> Result<KeyView> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        Ok(current(&self.db)?.view)
    }

    #[cfg(test)]
    pub(crate) fn fixture_register_integration(&mut self, owner: &str) -> Result<String> {
        let expected = self.integration_key(owner)?.version;
        let Mutation::Provisioned(result) = self.change_integration_key(
            owner,
            Change {
                expected,
                operation: crate::integration_key::Operation::Register,
            },
        )?
        else {
            return Err(Error::InvalidActivity);
        };
        Ok(result.bearer)
    }

    pub(crate) fn change_integration_key(&mut self, key: &str, update: Change) -> Result<Mutation> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        restore::allow_work(&tx)?;
        let status = current(&tx)?.view;
        if status.version != update.expected {
            return Err(Error::Conflict("stale integration key revision"));
        }
        let active = status.version.credential_id.is_some();
        let result = match update.operation {
            crate::integration_key::Operation::Revoke if !active => Mutation::Status(status),
            crate::integration_key::Operation::Revoke => {
                let status = persist(
                    &tx,
                    &self.keys,
                    status,
                    None,
                    "integration_key_revoked",
                    "user",
                )?;
                external_project_grants::retire(&tx, "user")?;
                Mutation::Status(status)
            }
            operation => {
                let registering = operation == crate::integration_key::Operation::Register;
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
                let view = persist(&tx, &self.keys, status, Some(&bearer), kind, "user")?;
                Mutation::Provisioned(Provisioned { view, bearer })
            }
        };
        tx.commit()?;
        Ok(result)
    }
}

fn persist(
    tx: &Transaction<'_>,
    keys: &Keys,
    view: KeyView,
    bearer: Option<&str>,
    kind: &'static str,
    actor: &'static str,
) -> Result<KeyView> {
    let new_credential = bearer.map(|_| Uuid::new_v4());
    let verifier = bearer
        .zip(new_credential)
        .map(|(value, id)| keys.integration_verifier(view.integration_id, id, value));
    persist_version(
        tx,
        view,
        new_credential,
        verifier.as_ref().map(|tag| tag.as_ref()),
        kind,
        actor,
    )
}

fn persist_version(
    tx: &Transaction<'_>,
    mut view: KeyView,
    new_credential: Option<Uuid>,
    verifier: Option<&[u8]>,
    kind: &'static str,
    actor: &'static str,
) -> Result<KeyView> {
    let generation = view
        .version
        .generation
        .checked_add(1)
        .ok_or(Error::InvalidActivity)?;
    let sequence = activity::record_instance_event(tx, kind, actor)?;
    let credential = new_credential.map(|id| id.to_string());
    let state_id = Uuid::new_v4();
    tx.execute(
        "INSERT INTO integration_key_history(generation,sequence,state_id,credential_id) VALUES(?,?,?,?)",
        params![generation, sequence, state_id.to_string(), credential],
    )?;
    tx.execute(
        "UPDATE integration_key SET generation=?,state_id=?,credential_id=?,verifier=? WHERE singleton=1",
        params![generation, state_id.to_string(), credential, verifier],
    )?;
    view.version = KeyVersion {
        generation,
        state_id,
        credential_id: new_credential,
    };
    Ok(view)
}

pub(crate) fn retire_for_restore(tx: &Transaction<'_>) -> Result<()> {
    let view = current(tx)?.view;
    // Even an inactive snapshot is a new branch of lifecycle history. Its
    // observation cannot be reused from the source or any sibling restore.
    persist_version(
        tx,
        view,
        None,
        None,
        "integration_key_restored_inactive",
        "server",
    )?;
    external_project_grants::retire(tx, "server")
}

#[cfg(test)]
pub(crate) fn provision_fixture(tx: &Transaction<'_>, keys: &Keys, bearer: &str) -> Result<()> {
    let view = current(tx)?.view;
    if view.version.generation == 0 && restore::identity(tx)?.is_none() {
        persist(
            tx,
            keys,
            view,
            Some(bearer),
            "integration_key_registered",
            "user",
        )?;
    }
    Ok(())
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let status = current(db)?;
    anyhow::ensure!(
        status.view.integration_id.get_version_num() == 4
            && status.view.version.state_id.get_version_num() == 4
            && (status.view.version.credential_id.is_some() == status.verifier.is_some())
            && status.verifier.as_ref().is_none_or(|v| v.len() == 32)
            && (restore::identity(db)?.is_none() || status.verifier.is_none()),
        "invalid integration key state"
    );
    let invalid: bool = db.query_row(
        "WITH history AS (
           SELECT h.*,a.kind,a.valid_subject,
                  row_number() OVER generations AS ordinal,
                  lag(h.sequence) OVER generations AS prev_sequence,
                  lag(h.credential_id) OVER generations AS prev_credential
           FROM integration_key_history h LEFT JOIN activity a USING(sequence)
           WINDOW generations AS (ORDER BY h.generation)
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
                      WHERE i.generation<>coalesce((SELECT max(generation) FROM history),0)
                         OR i.credential_id IS NOT (SELECT credential_id FROM history WHERE generation=i.generation)
                         OR (i.generation>0 AND i.state_id IS NOT (SELECT state_id FROM history WHERE generation=i.generation)))
            OR EXISTS(SELECT 1 FROM activity a
                      LEFT JOIN history h ON h.credential_id=a.external_credential_id
                      LEFT JOIN history following ON following.generation=h.generation+1
                      WHERE (a.kind='issue_transitioned' AND a.actor='external:tracer')<>(a.external_credential_id IS NOT NULL)
                         OR (a.external_credential_id IS NOT NULL AND (
                              h.sequence IS NULL OR h.sequence>=a.sequence OR following.sequence<=a.sequence)))",
        [], |r| r.get(0),
    )?;
    anyhow::ensure!(!invalid, "invalid integration credential history");
    let mut query = db.prepare(
        "SELECT credential_id FROM integration_key_history WHERE credential_id IS NOT NULL",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        anyhow::ensure!(
            canonical_uuid(&id).is_ok(),
            "invalid credential incarnation"
        );
    }
    Ok(())
}
