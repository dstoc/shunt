//! Named direct-user credentials under an existing membership.
use super::*;
use crate::member_enrollment::{KeyName, KeyView};

const MAX_ACTIVE_KEYS: u32 = 32;

#[derive(Clone, Copy)]
pub(crate) enum Mutation<'a> {
    Add(&'a str),
    Rotate { generation: i64, proof: &'a str },
    Revoke { generation: i64 },
}

pub(super) fn actor(db: &Connection, keys: &Keys, bearer: &str) -> Result<(String, Vec<u8>)> {
    if execution_access::is_owner(db, keys, bearer)? {
        return Err(Error::Unauthorized);
    }
    let proof = execution_access::fingerprint(bearer).ok_or(Error::Unauthorized)?;
    let locator = keys.member_locator(&proof).as_ref().to_vec();
    let user = active_account(db, &locator)?;
    Ok((user, locator))
}

pub(super) fn active_account(db: &Connection, locator: &[u8]) -> Result<String> {
    if crate::deployment::attached(db)? {
        return db
            .query_row(
                "SELECT c.user_id FROM registry.deployment_user_credentials c
             JOIN registry.deployment_memberships m ON m.user_id=c.user_id
             JOIN main.deployment_instance_binding b ON b.instance_id=m.instance
             JOIN main.instance_users u ON u.id=m.user_id
             WHERE c.locator=? AND c.retired=0 AND m.active=1 AND u.active=1",
                [locator],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Error::Unauthorized);
    }
    db.query_row(
        "SELECT c.user_id FROM member_credentials c JOIN instance_users u ON u.id=c.user_id
         WHERE c.locator=? AND c.retired=0 AND u.active=1",
        [locator],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::Unauthorized)
}

fn replacement(keys: &Keys, proof: &str) -> Result<Vec<u8>> {
    let bytes: [u8; 32] = hex::decode(proof)
        .ok()
        .and_then(|v| v.try_into().ok())
        .ok_or(Error::Invalid("invalid member fingerprint"))?;
    if keys.bootstrap_fingerprint(&bytes) {
        return Err(Error::Conflict(
            "bootstrap key cannot be enrolled as a member key",
        ));
    }
    Ok(keys.member_locator(&bytes).as_ref().to_vec())
}

fn insert(
    tx: &Transaction<'_>,
    keys: &Keys,
    user: &str,
    name: &str,
    generation: i64,
    locator: &[u8],
) -> Result<()> {
    let used: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM member_credentials WHERE locator=?)",
        [locator],
        |row| row.get(0),
    )?;
    if used {
        return Err(Error::Conflict("member key already registered"));
    }
    tx.execute(
        "INSERT INTO member_credentials(locator,seed_id,user_id,name,generation) VALUES(?,?,?,?,?)",
        params![locator, keys.fingerprint(), user, name, generation],
    )?;
    Ok(())
}

fn event(
    tx: &Transaction<'_>,
    kind: &str,
    author: &[u8],
    target: &[u8],
    previous: Option<&[u8]>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO member_key_events(kind,actor,target,previous) VALUES(?,?,?,?)",
        params![kind, author, target, previous],
    )?;
    Ok(())
}

impl Store {
    pub(crate) fn member_keys(&self, key: &str) -> Result<Vec<KeyView>> {
        let (user, actor) = actor(&self.db, &self.keys, key)?;
        let mut stmt = self.db.prepare(
            "SELECT c.name,c.generation,c.retired,c.locator=?2 FROM member_credentials c WHERE c.user_id=?1 AND c.retired=0 ORDER BY c.name",
        )?;
        Ok(stmt
            .query_map(params![user, actor], |row| {
                Ok(KeyView {
                    name: row.get(0)?,
                    generation: row.get(1)?,
                    revoked: row.get(2)?,
                    current: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn change_member_key(
        &mut self,
        key: &str,
        name: KeyName,
        op: Mutation<'_>,
    ) -> Result<KeyView> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if crate::deployment::attached(&tx)? {
            return Err(Error::Conflict(
                "deployment keys must be managed through the registry",
            ));
        }
        let (user, actor) = actor(&tx, &self.keys, key)?;
        let name = name.into_inner();
        let prev: Option<(i64, bool, Vec<u8>)> = tx.query_row(
            "SELECT generation,retired,locator FROM member_credentials WHERE user_id=? AND name=?
             ORDER BY generation DESC LIMIT 1",
            params![user, name], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?;
        let view = |generation, revoked, current| KeyView {
            name: name.clone(),
            generation,
            revoked,
            current,
        };
        let answer = match op {
            Mutation::Add(proof) => {
                let next = replacement(&self.keys, proof)?;
                if let Some((generation, retired, previous)) = prev {
                    if generation == 1 && !retired && next == previous {
                        return Ok(view(generation, false, actor == next));
                    }
                    return Err(Error::Conflict("member key name already registered"));
                }
                restore::allow_work(&tx)?;
                let slots: u32 = tx.query_row(
                    "SELECT count(*) FROM member_credentials WHERE user_id=? AND retired=0",
                    [&user],
                    |row| row.get(0),
                )?;
                if slots >= MAX_ACTIVE_KEYS {
                    return Err(Error::Conflict("active member key limit reached"));
                }
                insert(&tx, &self.keys, &user, &name, 1, &next)?;
                event(&tx, "add", &actor, &next, None)?;
                view(1, false, false)
            }
            Mutation::Rotate { generation, proof } => {
                let (current, retired, previous) = prev.ok_or(Error::Missing)?;
                let next_generation = generation
                    .checked_add(1)
                    .filter(|v| *v > 1)
                    .ok_or(Error::Invalid("invalid member key generation"))?;
                let next = replacement(&self.keys, proof)?;
                if current == next_generation && !retired && next == previous {
                    return Ok(view(current, false, actor == next));
                }
                if generation != current || retired {
                    return Err(Error::Conflict(
                        "member key generation changed or was revoked",
                    ));
                }
                restore::allow_work(&tx)?;
                tx.execute(
                    "UPDATE member_credentials SET retired=1 WHERE locator=?",
                    [&previous],
                )?;
                insert(&tx, &self.keys, &user, &name, next_generation, &next)?;
                event(&tx, "rotate", &actor, &next, Some(&previous))?;
                view(next_generation, false, false)
            }
            Mutation::Revoke { generation } => {
                let (current, retired, previous) = prev.ok_or(Error::Missing)?;
                if generation != current {
                    return Err(Error::Conflict("member key generation changed"));
                }
                if retired {
                    return Ok(view(current, true, false));
                }
                let another: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM member_credentials WHERE user_id=? AND retired=0 AND locator<>?)",
                    params![user, previous], |row| row.get(0),
                )?;
                if !another {
                    return Err(Error::Conflict("cannot revoke the last active member key"));
                }
                tx.execute(
                    "UPDATE member_credentials SET retired=1 WHERE locator=?",
                    [&previous],
                )?;
                event(&tx, "revoke", &actor, &previous, None)?;
                view(current, true, false)
            }
        };
        tx.commit()?;
        Ok(answer)
    }
}

pub(super) fn verify(db: &Connection) -> anyhow::Result<()> {
    verify_history(
        db,
        "member_credentials",
        "member_key_events",
        "instance_users",
        "u.id<>'user'",
    )
}

pub(crate) fn verify_deployment(db: &Connection) -> anyhow::Result<()> {
    verify_history(
        db,
        "deployment_user_credentials",
        "deployment_user_key_events",
        "deployment_users",
        "1=1",
    )
}

fn verify_history(
    db: &Connection,
    credentials: &str,
    events: &str,
    users: &str,
    scope: &str,
) -> anyhow::Result<()> {
    let query = format!(
        "WITH lifecycle AS (
           SELECT c.locator,c.user_id,c.name,c.generation,c.retired,
               issued.sequence AS issued,
               COALESCE(revoked.sequence,replaced.sequence) AS retired_at,
               issued.kind AS issue_kind,
               revoked.sequence IS NOT NULL AND replaced.sequence IS NOT NULL AS double_retire
           FROM {credentials} c
           LEFT JOIN {events} issued ON issued.target=c.locator AND issued.kind IN ('add','rotate')
           LEFT JOIN {events} revoked ON revoked.target=c.locator AND revoked.kind='revoke'
           LEFT JOIN {events} replaced ON replaced.previous=c.locator AND replaced.kind='rotate'
         )
         SELECT NOT EXISTS(
             SELECT 1 FROM lifecycle c WHERE
                 (c.retired<>(c.retired_at IS NOT NULL)) OR c.double_retire
                 OR (c.retired_at IS NOT NULL AND c.retired_at<=COALESCE(c.issued,0))
                 OR (c.issued IS NULL)<>(c.name='default' AND c.generation=1)
                 OR (c.generation>1 AND c.issue_kind IS NOT 'rotate')
         ) AND NOT EXISTS(
             SELECT 1 FROM {events} e
             JOIN lifecycle actor ON actor.locator=e.actor JOIN lifecycle target ON target.locator=e.target
             LEFT JOIN lifecycle old ON old.locator=e.previous
             WHERE actor.user_id<>target.user_id OR COALESCE(actor.issued,0)>=e.sequence
                 OR (actor.retired_at IS NOT NULL AND actor.retired_at<e.sequence)
                 OR (e.kind='add' AND target.generation<>1)
                 OR (e.kind='rotate' AND (old.user_id,old.name,old.generation)
                     IS NOT (target.user_id,target.name,target.generation-1))
         ) AND NOT EXISTS(
             SELECT 1 FROM {users} u WHERE {scope}
             AND (SELECT count(*) FROM lifecycle c WHERE c.user_id=u.id AND c.retired=0) NOT BETWEEN 1 AND ?
         )");
    let valid: bool = db.query_row(&query, [MAX_ACTIVE_KEYS], |row| row.get(0))?;
    anyhow::ensure!(valid, "inconsistent member key history");
    let mut names = db.prepare(&format!("SELECT DISTINCT name FROM {credentials}"))?;
    let mut rows = names.query([])?;
    while let Some(row) = rows.next()? {
        anyhow::ensure!(
            KeyName::new(row.get(0)?).is_ok(),
            "invalid stored member key name"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_key_cannot_be_reused_for_member_access() -> anyhow::Result<()> {
        let owner = format!("sk-shu-{}", "89".repeat(32));
        let member = format!("sk-shu-{}", "a8".repeat(32));
        let keys = Keys::server(&"56".repeat(32), &owner)?;
        let mut store = Store::open(Path::new(":memory:"), keys, String::new(), None)?;
        let proof = |key: &str| hex::encode(execution_access::fingerprint(key).unwrap());
        assert!(
            store
                .grant_member(&owner, "alice".into(), &proof(&owner))
                .is_err()
        );
        store.grant_member(&owner, "alice".into(), &proof(&member))?;
        let name = KeyName::new("laptop".into()).unwrap();
        assert!(
            store
                .change_member_key(&member, name, Mutation::Add(&proof(&owner)))
                .is_err()
        );
        assert!(store.member_keys(&owner).is_err());
        Ok(())
    }

    #[test]
    fn verifier_requires_issuance_and_same_account_event_provenance() -> anyhow::Result<()> {
        let keys = Keys::server(&"12".repeat(32), "owner-key")?;
        let mut store = Store::open(Path::new(":memory:"), keys, String::new(), None)?;
        let alice = format!("sk-shu-{}", "ab".repeat(32));
        let bob = format!("sk-shu-{}", "cd".repeat(32));
        let extra = format!("sk-shu-{}", "ef".repeat(32));
        let proof = |key: &str| hex::encode(execution_access::fingerprint(key).unwrap());
        store.grant_member("owner-key", "alice".into(), &proof(&alice))?;
        store.grant_member("owner-key", "bob".into(), &proof(&bob))?;
        let name = KeyName::new("laptop".into()).unwrap();
        store.change_member_key(&alice, name, Mutation::Add(&proof(&extra)))?;
        verify(&store.db)?;
        let tx = store.db.transaction()?;
        tx.execute("UPDATE member_key_events SET actor=(SELECT locator FROM member_credentials WHERE user_id='bob')", [])?;
        assert!(verify(&tx).is_err());
        tx.rollback()?;
        store.revoke_member("owner-key", "bob".into())?;
        verify(&store.db)?;
        let tx = store.db.transaction()?;
        let bob_locator = replacement(&store.keys, &proof(&bob))?;
        tx.execute(
            "UPDATE member_credentials SET retired=1 WHERE locator=?",
            [&bob_locator],
        )?;
        event(&tx, "revoke", &bob_locator, &bob_locator, None)?;
        assert!(verify(&tx).is_err());
        tx.rollback()?;
        store.db.execute("DELETE FROM member_key_events", [])?;
        assert!(verify(&store.db).is_err());
        Ok(())
    }
}
