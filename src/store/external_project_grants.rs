//! Durable grants for the one configured external actor.

use super::*;
use std::collections::BTreeSet;

const MAX_PROJECTS: usize = 32;
const GRANTED: &str = "external_project_granted";
const REVOKED: &str = "external_project_revoked";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GrantObservation {
    pub generation: i64,
    pub key_audit_id: Uuid,
    pub sequence: i64,
}

fn latest(db: &Connection) -> Result<Option<(GrantObservation, bool)>> {
    let row = db
        .query_row(
            "SELECT g.generation,g.key_audit_id,g.sequence,a.kind='external_project_granted'
             FROM external_project_grants g JOIN activity a ON a.sequence=g.sequence
             ORDER BY g.generation DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    row.map(|(generation, id, sequence, active)| {
        Ok((
            GrantObservation {
                generation,
                key_audit_id: parse_id(&id)?,
                sequence,
            },
            active,
        ))
    })
    .transpose()
}

fn write(
    tx: &Transaction<'_>,
    previous: i64,
    audit_id: Uuid,
    projects: &BTreeSet<&str>,
    actor: &str,
) -> Result<GrantObservation> {
    let generation = previous.checked_add(1).ok_or(Error::Conflict(
        "external project grant generation exhausted",
    ))?;
    let kind = if projects.is_empty() {
        REVOKED
    } else {
        GRANTED
    };
    let sequence = activity::record_instance_event(tx, kind, actor)?;
    tx.execute(
        "INSERT INTO external_project_grants(generation,sequence,key_audit_id) VALUES(?,?,?)",
        params![generation, sequence, audit_id.to_string()],
    )?;
    for project in projects {
        tx.execute(
            "INSERT INTO external_project_grant_members(generation,project_id) VALUES(?,?)",
            params![generation, project],
        )?;
    }
    Ok(GrantObservation {
        generation,
        key_audit_id: audit_id,
        sequence,
    })
}

// A configured key change or an offline restore ends the previous grant.
// Restoring an older key configuration cannot reopen a historical grant.
pub(crate) fn reconcile_credential(tx: &Transaction<'_>, configured: Option<Uuid>) -> Result<()> {
    if let Some((grant, true)) = latest(tx)?
        && configured != Some(grant.key_audit_id)
    {
        write(
            tx,
            grant.generation,
            grant.key_audit_id,
            &BTreeSet::new(),
            "server",
        )?;
    }
    Ok(())
}

impl Store {
    // Owner and integration entry points are added by later slices.
    #[allow(dead_code)]
    pub(crate) fn set_external_project_grant(
        &mut self,
        user: &str,
        expected_generation: i64,
        projects: &[String],
    ) -> Result<Option<GrantObservation>> {
        self.owner_issue_project(user, None)?;
        if projects.len() > MAX_PROJECTS {
            return Err(Error::Invalid("too many explicit project IDs"));
        }
        let selected = projects.iter().map(String::as_str).collect::<BTreeSet<_>>();
        if selected.len() != projects.len() {
            return Err(Error::Invalid("duplicate project ID"));
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        restore::allow_work(&tx)?;
        let current = latest(&tx)?;
        let generation = current.as_ref().map_or(0, |(grant, _)| grant.generation);
        if generation != expected_generation {
            return Err(Error::Conflict("stale external project grant generation"));
        }
        let audit_id = if selected.is_empty() {
            let Some((grant, true)) = current else {
                return Ok(None);
            };
            grant.key_audit_id
        } else {
            for project in &selected {
                shunt::context::validate_id(project, "invalid project ID")
                    .map_err(Error::Invalid)?;
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?)",
                    [project],
                    |r| r.get(0),
                )?;
                if !exists {
                    return Err(Error::Missing);
                }
            }
            let audit_id = self
                .keys
                .external_audit_id()
                .ok_or(Error::Conflict("no external credential configured"))?;
            if let Some((grant, true)) = current {
                let mut query = tx.prepare(
                    "SELECT project_id FROM external_project_grant_members WHERE generation=? ORDER BY project_id"
                )?;
                let existing = query
                    .query_map([generation], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if grant.key_audit_id == audit_id
                    && existing
                        .iter()
                        .map(String::as_str)
                        .eq(selected.iter().copied())
                {
                    return Ok(Some(grant));
                }
            }
            audit_id
        };
        let grant = write(&tx, generation, audit_id, &selected, "user")?;
        tx.commit()?;
        Ok(Some(grant))
    }
}

// Pass the mutation transaction for a commit-time authority check. This
// establishes only project authority. Route and workflow checks are separate.
#[allow(dead_code)]
pub(crate) fn explicit_grant(
    db: &Connection,
    keys: &Keys,
    key: &str,
    project: &str,
) -> Result<Option<GrantObservation>> {
    if !keys.external(key) {
        return Err(Error::Unauthorized);
    }
    if restore::identity(db)?.is_some() {
        return Ok(None);
    }
    let Some((grant, true)) = latest(db)? else {
        return Ok(None);
    };
    if keys.external_audit_id() != Some(grant.key_audit_id) {
        return Ok(None);
    }
    let contains: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM external_project_grant_members WHERE generation=? AND project_id=?)",
        params![grant.generation, project],
        |r| r.get(0),
    )?;
    Ok(contains.then_some(grant))
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let invalid: bool = db.query_row(
        "WITH history AS (
           SELECT g.*, a.kind, a.valid_subject,
                  row_number() OVER revisions AS ordinal,
                  lag(g.sequence) OVER revisions AS previous_sequence,
                  lag(g.key_audit_id) OVER revisions AS previous_key,
                  lag(a.kind) OVER revisions AS previous_kind
           FROM external_project_grants g LEFT JOIN activity a ON a.sequence=g.sequence
           WINDOW revisions AS (ORDER BY g.generation)
         ), member_counts AS (
           SELECT generation, count(*) AS projects
           FROM external_project_grant_members GROUP BY generation
         )
         SELECT EXISTS(
           SELECT 1 FROM history h LEFT JOIN member_counts m USING(generation)
           WHERE generation<>ordinal OR sequence<=previous_sequence OR valid_subject IS NOT 1
             OR kind NOT IN ('external_project_granted','external_project_revoked')
             OR (kind='external_project_granted' AND (
                  coalesce(m.projects,0) NOT BETWEEN 1 AND ?1
                  OR (previous_kind='external_project_granted' AND previous_key<>key_audit_id)))
             OR (kind='external_project_revoked' AND (
                  m.projects IS NOT NULL OR previous_kind IS NOT 'external_project_granted'
                  OR previous_key<>key_audit_id))
         ) OR EXISTS(
           SELECT 1 FROM activity a LEFT JOIN external_project_grants g USING(sequence)
           WHERE a.kind IN ('external_project_granted','external_project_revoked') AND g.generation IS NULL
         ) OR EXISTS(
           SELECT 1 FROM external_project_grant_members m
           LEFT JOIN external_project_grants g USING(generation)
           LEFT JOIN activity created ON created.project_id=m.project_id
             AND created.project_default_workflow_revision=1 AND created.kind='project_created'
           WHERE g.sequence IS NULL OR created.sequence IS NULL OR created.sequence>=g.sequence
         )",
        [MAX_PROJECTS],
        |r| r.get(0),
    )?;
    anyhow::ensure!(!invalid, "invalid external project grant history");
    let mut statement = db.prepare("SELECT DISTINCT key_audit_id FROM external_project_grants")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        anyhow::ensure!(
            Uuid::parse_str(&id)
                .is_ok_and(|value| value.get_version_num() == 8 && value.to_string() == id),
            "invalid external key audit ID"
        );
    }
    anyhow::ensure!(
        restore::identity(db)?.is_none() || !latest(db)?.is_some_and(|(_, active)| active),
        "held restore contains an active explicit external project grant"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "fixture-owner";
    const RUNNER: &str = "fixture-runner";
    const KEY: &str = "ext_fixture";
    const NEW_KEY: &str = "ext_replacement";

    fn open(path: &Path, key: Option<&str>) -> anyhow::Result<Store> {
        Store::open(
            path,
            Keys::new(&"ab".repeat(32), USER, RUNNER, key)?,
            Err("no fixture checkout".into()),
            String::new(),
            None,
        )
    }

    fn project(store: &mut Store, id: &str, name: &str) {
        store
            .owner_create_project(
                USER,
                crate::project_pause::CreateProject {
                    id: id.into(),
                    name: name.into(),
                    workflow_id: definitions::STARTER_WORKFLOW,
                    workflow_revision: WORKFLOW_REVISION,
                },
            )
            .unwrap();
    }

    fn set(
        store: &mut Store,
        generation: i64,
        projects: &[&str],
    ) -> Result<Option<GrantObservation>> {
        store.set_external_project_grant(
            USER,
            generation,
            &projects.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        )
    }

    fn read(store: &Store, key: &str, project: &str) -> Result<Option<GrantObservation>> {
        explicit_grant(&store.db, &store.keys, key, project)
    }

    #[test]
    fn explicit_sets_are_generation_checked_and_historical() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("source");
        let mut store = open(&path, Some(KEY))?;
        project(&mut store, "ops", "Operations");
        assert!(store.keys.external(KEY));
        assert!(read(&store, KEY, "default")?.is_none());
        assert!(matches!(
            store.set_external_project_grant(KEY, 0, &["ops".into()]),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(set(&mut store, 0, &["all"]), Err(Error::Missing)));
        assert!(matches!(
            set(&mut store, 0, &["Operations"]),
            Err(Error::Invalid(_) | Error::Missing)
        ));
        assert!(matches!(
            set(&mut store, 0, &["ops", "ops"]),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            set(&mut store, 0, &["ops"; MAX_PROJECTS + 1]),
            Err(Error::Invalid(_))
        ));

        let first = set(&mut store, 0, &["ops", "default"])?.unwrap();
        assert_eq!(first.generation, 1);
        assert_eq!(
            set(&mut store, 1, &["default", "ops"])?.as_ref(),
            Some(&first)
        );
        assert!(matches!(
            set(&mut store, 0, &["ops"]),
            Err(Error::Conflict(_))
        ));
        project(&mut store, "later", "Later project");
        assert!(read(&store, KEY, "later")?.is_none());
        assert_eq!(read(&store, KEY, "ops")?.as_ref(), Some(&first));
        assert!(matches!(
            read(&store, RUNNER, "ops"),
            Err(Error::Unauthorized)
        ));
        let second = set(&mut store, 1, &["ops"])?.unwrap();
        assert!(read(&store, KEY, "default")?.is_none());
        assert_eq!(second.key_audit_id, first.key_audit_id);
        assert!(second.sequence > first.sequence);
        let revoked = set(&mut store, 2, &[])?.unwrap();
        assert!(revoked.sequence > second.sequence);
        assert_eq!(revoked.key_audit_id, first.key_audit_id);
        assert!(read(&store, KEY, "ops")?.is_none());
        assert!(set(&mut store, 3, &[])?.is_none());
        assert!(store.keys.external(KEY));
        verify(&store.db)?;
        drop(store);

        let store = open(&path, Some(KEY))?;
        assert_eq!(latest(&store.db)?, Some((revoked, false)));
        assert!(read(&store, KEY, "ops")?.is_none());
        Ok(())
    }

    #[test]
    fn restart_with_a_different_credential_revokes_without_reopening_the_old_grant()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("source");
        let mut store = open(&path, Some(KEY))?;
        project(&mut store, "ops", "Operations");
        let original = set(&mut store, 0, &["ops"])?.unwrap();
        drop(store);

        let mut store = open(&path, Some(NEW_KEY))?;
        let (revoked, active) = latest(&store.db)?.unwrap();
        assert!(!active);
        assert_eq!(revoked.generation, 2);
        assert_eq!(revoked.key_audit_id, original.key_audit_id);
        assert!(revoked.sequence > original.sequence);
        assert!(read(&store, NEW_KEY, "ops")?.is_none());
        assert!(matches!(read(&store, KEY, "ops"), Err(Error::Unauthorized)));
        let replacement = set(&mut store, 2, &["ops"])?.unwrap();
        assert_ne!(replacement.key_audit_id, original.key_audit_id);
        drop(store);

        let mut store = open(&path, Some(KEY))?;
        assert!(read(&store, KEY, "ops")?.is_none());
        let grant = set(&mut store, 4, &["ops"])?.unwrap();
        assert_eq!(grant.key_audit_id, original.key_audit_id);
        assert_eq!(grant.generation, 5);
        drop(store);

        let mut store = open(&path, None)?;
        assert!(matches!(
            set(&mut store, 6, &["ops"]),
            Err(Error::Conflict(_))
        ));
        assert_eq!(latest(&store.db)?.unwrap().0.generation, 6);
        Ok(())
    }

    #[test]
    fn restore_of_an_older_grant_requires_explicit_regrant_and_rejects_bad_history()
    -> anyhow::Result<()> {
        use crate::backup;
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let source = root.join("source");
        let bundle = root.join("bundle");
        let target = root.join("restored");
        let reference = schema_reference()?;
        let mut store = open(&source, Some(KEY))?;
        project(&mut store, "ops", "Operations");
        let original = set(&mut store, 0, &["ops"])?.unwrap();
        project(&mut store, "later", "Later project");
        drop(store);
        backup::backup(&source, &bundle, &reference)?;
        let mut store = open(&source, Some(KEY))?;
        set(&mut store, 1, &[])?;
        drop(store);

        let report = backup::restore(&bundle, &target, &reference)?;
        let restore_id = report.restore.unwrap().restore_id;
        let mut store = open(&target.join("shunt.sqlite"), Some(KEY))?;
        let (revoked, active) = latest(&store.db)?.unwrap();
        assert!(!active);
        assert_eq!(revoked.key_audit_id, original.key_audit_id);
        assert_eq!(revoked.generation, 2);
        assert!(read(&store, KEY, "ops")?.is_none());
        assert!(matches!(
            set(&mut store, 2, &["ops"]),
            Err(Error::Conflict("dispatch held after restore"))
        ));
        drop(store);

        let mut store = open(&target.join("shunt.sqlite"), Some(KEY))?;
        store.activate_restored(USER, restore_id, true)?;
        assert!(read(&store, KEY, "ops")?.is_none());
        assert_eq!(set(&mut store, 2, &["ops"])?.unwrap().generation, 3);
        assert!(read(&store, KEY, "ops")?.is_some());
        drop(store);

        let image = bundle.join("shunt.sqlite");
        Connection::open(&image)?.execute(
            "UPDATE external_project_grant_members SET project_id='later' WHERE generation=1",
            [],
        )?;
        let bytes = std::fs::read(&image)?;
        let manifest_path = bundle.join("manifest.json");
        let mut manifest: Value = serde_json::from_slice(&std::fs::read(&manifest_path)?)?;
        manifest["bytes"] = json!(bytes.len());
        manifest["sha256"] = json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &bytes
        )));
        std::fs::write(manifest_path, serde_json::to_vec(&manifest)?)?;
        let invalid = root.join("invalid");
        for result in [
            backup::verify(&bundle, &reference),
            backup::restore(&bundle, &invalid, &reference),
        ] {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("invalid external project grant history")
            );
        }
        assert!(!invalid.exists());
        Ok(())
    }
}
