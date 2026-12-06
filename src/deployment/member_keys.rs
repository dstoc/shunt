//! A deployment user owns their credential slots independently of membership.
use super::Registry;
use crate::{
    auth::{Keys, member_fingerprint},
    member_enrollment::{KeyName, KeyView},
    store::{Error, member_keys::Mutation},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

type Result<T> = std::result::Result<T, Error>;
const MAX_ACTIVE_KEYS: u32 = 32;

pub(super) fn direct(db: &Connection, keys: &Keys, bearer: &str) -> Result<(String, Vec<u8>)> {
    let proof = member_fingerprint(bearer).ok_or(Error::Unauthorized)?;
    let locator = keys.member_locator(&proof).as_ref().to_vec();
    let user = db
        .query_row(
            "SELECT user_id FROM deployment_user_credentials WHERE locator=? AND retired=0",
            [&locator],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::Unauthorized)?;
    Ok((user, locator))
}

impl Registry {
    pub(crate) fn member_keys(&self, keys: &Keys, key: &str) -> Result<Vec<KeyView>> {
        let (user, actor) = direct(&self.db, keys, key)?;
        let mut query = self.db.prepare(
            "SELECT name,generation,locator=?2 FROM deployment_user_credentials
             WHERE user_id=?1 AND retired=0 ORDER BY name",
        )?;
        Ok(query
            .query_map(params![user, actor], |row| {
                Ok(KeyView {
                    name: row.get(0)?,
                    generation: row.get(1)?,
                    revoked: false,
                    current: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn change_member_key(
        &mut self,
        keys: &Keys,
        key: &str,
        name: KeyName,
        op: Mutation<'_>,
    ) -> Result<KeyView> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (user, actor) = direct(&tx, keys, key)?;
        let name = name.into_inner();
        let previous: Option<(i64, bool, Vec<u8>)> = tx.query_row(
            "SELECT generation,retired,locator FROM deployment_user_credentials WHERE user_id=? AND name=?
             ORDER BY generation DESC LIMIT 1",
            params![user, name], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?;
        let view = |generation, revoked, current| KeyView {
            name: name.clone(),
            generation,
            revoked,
            current,
        };
        let (operation, generation, next, old) = match op {
            Mutation::Add(proof) => {
                let next = replacement(keys, proof)?;
                if let Some((generation, retired, previous)) = previous {
                    if generation == 1 && !retired && next == previous {
                        return Ok(view(1, false, actor == next));
                    }
                    return Err(Error::Conflict("member key name already registered"));
                }
                let slots: u32 = tx.query_row(
                    "SELECT count(*) FROM deployment_user_credentials WHERE user_id=? AND retired=0",
                    [&user], |row| row.get(0),
                )?;
                if slots >= MAX_ACTIVE_KEYS {
                    return Err(Error::Conflict("active member key limit reached"));
                }
                ("add", 1, next, None)
            }
            Mutation::Rotate { generation, proof } => {
                let (current, retired, old) = previous.ok_or(Error::Missing)?;
                let next_generation = generation
                    .checked_add(1)
                    .filter(|v| *v > 1)
                    .ok_or(Error::Invalid("invalid member key generation"))?;
                let next = replacement(keys, proof)?;
                if current == next_generation && !retired && next == old {
                    return Ok(view(current, false, actor == next));
                }
                if generation != current || retired {
                    return Err(Error::Conflict(
                        "member key generation changed or was revoked",
                    ));
                }
                ("rotate", next_generation, next, Some(old))
            }
            Mutation::Revoke { generation } => {
                let (current, retired, previous) = previous.ok_or(Error::Missing)?;
                if generation != current {
                    return Err(Error::Conflict("member key generation changed"));
                }
                if retired {
                    return Ok(view(current, true, false));
                }
                if !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM deployment_user_credentials WHERE user_id=? AND retired=0 AND locator<>?)",
                    params![user, previous], |row| row.get::<_, bool>(0),
                )? {
                    return Err(Error::Conflict("cannot revoke the last active member key"));
                }
                ("revoke", current, previous, None)
            }
        };
        let revoked = operation == "revoke";
        if let Some(locator) = old.as_ref().or_else(|| revoked.then_some(&next)) {
            tx.execute(
                "UPDATE deployment_user_credentials SET retired=1 WHERE locator=?",
                [locator],
            )?;
        }
        if !revoked {
            let used: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM deployment_user_credentials WHERE locator=?)",
                [&next],
                |row| row.get(0),
            )?;
            if used {
                return Err(Error::Conflict("member key already registered"));
            }
            tx.execute(
                "INSERT INTO deployment_user_credentials(locator,user_id,name,generation,retired) VALUES(?,?,?,?,0)",
                params![next, user, name, generation],
            )?;
        }
        tx.execute(
            "INSERT INTO deployment_user_key_events(kind,actor,target,previous) VALUES(?,?,?,?)",
            params![operation, actor, next, old],
        )?;
        tx.commit()?;
        Ok(view(generation, revoked, false))
    }
}

fn replacement(keys: &Keys, proof: &str) -> Result<Vec<u8>> {
    let proof: [u8; 32] = hex::decode(proof)
        .ok()
        .and_then(|raw| raw.try_into().ok())
        .ok_or(Error::Invalid("invalid member fingerprint"))?;
    Ok(keys.member_locator(&proof).as_ref().to_vec())
}

pub(super) fn verify_move_history(db: &Connection, owner: &super::UserId) -> anyhow::Result<()> {
    let invalid: bool = db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM main.direct_move_audit m JOIN main.activity a USING(sequence)
           LEFT JOIN registry.deployment_user_credentials c ON c.locator=m.deployment_credential
           WHERE (m.deployment_credential IS NOT NULL AND (
             c.user_id IS NOT CASE WHEN a.actor='user' THEN ? ELSE a.actor END
             OR (m.deployment_key_through<>0 AND NOT EXISTS (
               SELECT 1 FROM registry.deployment_user_key_events e WHERE e.sequence=m.deployment_key_through))
             OR (NOT (c.name='default' AND c.generation=1) AND NOT EXISTS (
               SELECT 1 FROM registry.deployment_user_key_events e
               WHERE e.target=c.locator AND e.kind IN ('add','rotate') AND e.sequence<=m.deployment_key_through))
             OR EXISTS (
               SELECT 1 FROM registry.deployment_user_key_events e WHERE
                 ((e.kind='revoke' AND e.target=c.locator) OR (e.kind='rotate' AND e.previous=c.locator))
                 AND e.sequence<=m.deployment_key_through)
           )) OR m.member_credential IS NOT NULL
         )",
        [owner.as_str()], |row| row.get(0),
    )?;
    anyhow::ensure!(!invalid, "inconsistent deployment credential provenance");
    Ok(())
}
