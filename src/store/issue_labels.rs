//! Versioned, case-sensitive issue labels used by routing.

use super::*;
use crate::issue_labels::{Change, Labels, MAX_LABELS, Operation, valid_label};

const ADDED: &str = "issue_labels_added";
const REMOVED: &str = "issue_labels_removed";

pub(super) fn read(db: &Connection, issue: &str) -> Result<Vec<String>> {
    let mut query = db
        .prepare_cached("SELECT label FROM issue_labels WHERE issue_id=? ORDER BY label LIMIT ?")?;
    let labels: Vec<_> = query
        .query_map(params![issue, MAX_LABELS + 1], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<_>>()?;
    if labels.len() > MAX_LABELS || !labels.iter().all(|label| valid_label(label)) {
        return Err(Error::InvalidActivity);
    }
    Ok(labels)
}

impl Store {
    pub(crate) fn issue_labels(
        &mut self,
        key: &str,
        project: &str,
        reference: &str,
    ) -> Result<Labels> {
        let tx = self.db.transaction()?;
        if crate::api_key::Kind::of(key) == Some(crate::api_key::Kind::Integration) {
            external_project_grants::read_project_grant(
                &tx,
                &self.keys,
                key,
                project,
                crate::integration_grant::Capability::ReadIssues,
            )?;
        } else {
            execution_access::direct_principal(&tx, &self.keys, key)?;
        }
        let issue = issues::resolve_project_path_issue(&tx, project, reference)?.to_string();
        Ok(Labels {
            version: comments::issue_version(&tx, &issue)?,
            labels: read(&tx, &issue)?,
        })
    }

    pub(crate) fn change_issue_label(
        &mut self,
        key: &str,
        project: &str,
        reference: &str,
        change: Result<Change>,
    ) -> Result<(Labels, bool)> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let actor = execution_access::direct_principal(&tx, &self.keys, key)?;
        let issue = issues::resolve_project_path_issue(&tx, project, reference)?.to_string();
        let change = change?;
        if !valid_label(&change.label) {
            return Err(Error::Invalid(
                "label must be 1 to 64 bytes without control characters or surrounding whitespace",
            ));
        }
        if change.base_version < 1 {
            return Err(Error::Invalid("expected a positive issue version"));
        }
        project_archive::allow_write(&tx, project)?;
        let version = comments::issue_version(&tx, &issue)?;
        if version != change.base_version {
            return Err(Error::Conflict("stale issue version"));
        }
        let mut labels = read(&tx, &issue)?;
        let present = labels.binary_search(&change.label);
        let kind = match (change.operation, present) {
            (Operation::Add, Err(index)) => {
                if labels.len() == MAX_LABELS {
                    return Err(Error::Conflict("issue already has 32 labels"));
                }
                labels.insert(index, change.label.clone());
                ADDED
            }
            (Operation::Remove, Ok(index)) => {
                labels.remove(index);
                REMOVED
            }
            _ => return Ok((Labels { version, labels }, false)),
        };
        let next = version
            .checked_add(1)
            .ok_or(Error::Conflict("issue version exhausted"))?;
        // The version trigger withdraws the old route and records its exit
        // in this transaction without changing the claim, visit or strikes.
        tx.execute(
            "UPDATE issues SET version=? WHERE id=?",
            params![next, issue],
        )?;
        let sequence: i64 = tx.query_row(
            "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version)
             SELECT ?,?,id,workflow_state,version FROM issues WHERE id=?
             RETURNING sequence",
            params![kind, actor.id(), issue],
            |row| row.get(0),
        )?;
        if change.operation == Operation::Add {
            tx.execute(
                "INSERT INTO issue_labels(issue_id,label,added_sequence) VALUES(?,?,?)",
                params![issue, change.label, sequence],
            )?;
        } else {
            tx.execute(
                "DELETE FROM issue_labels WHERE issue_id=? AND label=?",
                params![issue, change.label],
            )?;
        }
        tx.commit()?;
        Ok((
            Labels {
                version: next,
                labels,
            },
            true,
        ))
    }
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    {
        let mut statement = db.prepare(
            "SELECT CASE WHEN octet_length(label) BETWEEN 1 AND 64 THEN label END,
                    a.kind, a.issue_id IS l.issue_id
             FROM issue_labels l LEFT JOIN activity a ON a.sequence=l.added_sequence",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let label: Option<String> = row.get(0)?;
            let kind: Option<String> = row.get(1)?;
            anyhow::ensure!(
                label.as_deref().is_some_and(valid_label)
                    && kind.as_deref() == Some(ADDED)
                    && row.get::<_, bool>(2)?,
                "invalid issue label or add event"
            );
        }
    }
    let invalid: bool = db.query_row(
        "WITH edits AS (
            SELECT a.*,i.version,
                   sum(CASE a.kind WHEN 'issue_labels_added' THEN 1 ELSE -1 END)
                     OVER (PARTITION BY a.issue_id ORDER BY a.sequence) AS live_count,
                   lag(a.issue_version,1,1) OVER (PARTITION BY a.issue_id ORDER BY a.sequence) AS previous_version
            FROM activity a LEFT JOIN issues i ON i.id=a.issue_id
            WHERE a.kind IN ('issue_labels_added','issue_labels_removed')
         ), balances AS (
            SELECT issue_id, sum(CASE kind WHEN 'issue_labels_added' THEN 1 ELSE -1 END) AS total
            FROM edits GROUP BY issue_id
         )
         SELECT EXISTS(
            SELECT 1 FROM edits
            WHERE version IS NULL OR issue_version IS NULL OR issue_version<=previous_version
              OR issue_version>version OR live_count NOT BETWEEN 0 AND ?1
              OR run_id IS NOT NULL OR claim_id IS NOT NULL OR route_actor IS NOT NULL
              OR external_credential_id IS NOT NULL OR route_project_id IS NOT NULL
              OR route_grant_id IS NOT NULL OR action IS NOT NULL OR from_state IS NOT NULL
              OR from_entry_version IS NOT NULL OR workflow_revision IS NOT NULL
              OR definition_revision IS NULL OR project_id IS NOT NULL OR member_id IS NOT NULL
         ) OR EXISTS(
            SELECT 1 FROM balances b
            WHERE total<>(SELECT count(*) FROM issue_labels l WHERE l.issue_id=b.issue_id)
         )",
        [MAX_LABELS],
        |row| row.get(0),
    )?;
    anyhow::ensure!(!invalid, "inconsistent issue label event history");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "test-user";

    fn request(version: i64, operation: Operation, label: &str) -> Result<Change> {
        Ok(Change {
            base_version: version,
            operation,
            label: label.into(),
        })
    }

    #[test]
    fn label_bounds_actor_and_atomic_activity() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let issue = recovery_tests::issue(&mut store).to_string();
        let member = format!("sk-shu-{}", "fe".repeat(32));
        let proof = hex::encode(execution_access::fingerprint(&member).unwrap());
        store.grant_member(USER, "member".into(), &proof)?;
        let add = |store: &mut Store, key: &str, base, label: &str| {
            store.change_issue_label(key, "default", &issue, request(base, Operation::Add, label))
        };
        let long = "é".repeat(33);
        let max = "é".repeat(32);
        for invalid in [
            "",
            " leading",
            "trailing ",
            "space\u{2003}",
            "a\u{0085}b",
            &long,
        ] {
            assert!(matches!(
                add(&mut store, &member, 1, invalid),
                Err(Error::Invalid(_))
            ));
        }
        assert!(matches!(
            add(&mut store, &member, 0, "valid"),
            Err(Error::Invalid(_))
        ));

        assert!(add(&mut store, &member, 1, "Case")?.1);
        assert!(add(&mut store, &member, 2, "case")?.1);
        assert!(add(&mut store, &member, 3, &max)?.1);
        let before = store.issue_labels(USER, "default", &issue)?;
        assert_eq!(before.labels, ["Case", "case", &max]);
        assert!(!add(&mut store, &member, 4, "case")?.1);
        assert!(matches!(
            add(&mut store, &member, 3, "case"),
            Err(Error::Conflict("stale issue version"))
        ));
        assert!(matches!(
            store.issue_labels(USER, "different", &issue),
            Err(Error::Missing)
        ));
        assert!(matches!(
            store.change_issue_label(
                USER,
                "default",
                "different/1",
                request(4, Operation::Add, "x")
            ),
            Err(Error::Invalid(_))
        ));
        let first: (String, i64) = store.db.query_row(
            "SELECT a.actor,a.issue_version FROM activity a JOIN issue_labels l ON l.added_sequence=a.sequence
             WHERE l.issue_id=? AND l.label='Case'",
            [&issue],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(first, ("member".into(), 2));

        store.db.execute_batch(
            "CREATE TEMP TRIGGER refuse_label_event BEFORE INSERT ON main.activity
             WHEN NEW.kind='issue_labels_added' BEGIN SELECT RAISE(ABORT,'fixture refusal'); END;",
        )?;
        assert!(add(&mut store, USER, 4, "rolled back").is_err());
        store.db.execute_batch("DROP TRIGGER refuse_label_event")?;
        assert_eq!(
            serde_json::to_value(store.issue_labels(USER, "default", "1")?)?,
            serde_json::to_value(&before)?
        );
        for (i, version) in (4..=32).enumerate() {
            assert!(add(&mut store, USER, version, &format!("n{i}"))?.1);
        }
        assert!(matches!(
            add(&mut store, USER, 33, "33rd"),
            Err(Error::Conflict("issue already has 32 labels"))
        ));
        assert!(
            store
                .change_issue_label(
                    USER,
                    "default",
                    &issue,
                    request(33, Operation::Remove, "case")
                )?
                .1
        );
        assert!(add(&mut store, USER, 34, "replacement")?.1);

        store.revoke_member(USER, "member".into())?;
        assert!(matches!(
            add(&mut store, &member, 35, "after revoke"),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            store.issue_labels(&member, "default", &issue),
            Err(Error::Unauthorized)
        ));
        let final_snapshot = store.issue_labels(USER, "default", &issue)?;
        assert_eq!(final_snapshot.version, 35);
        assert_eq!(final_snapshot.labels.len(), 32);
        verify(&store.db)?;
        execution_access::verify(&store.db)?;
        Ok(())
    }

    #[test]
    fn labels_fence_old_observations_and_route_only_the_edited_issue() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let local = recovery_tests::issue(&mut store).to_string();
        let sibling = Uuid::new_v4().to_string();
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'ops','Ops',default_workflow_id FROM projects WHERE id='default'",
            [],
        )?;
        store.db.execute(
            "INSERT INTO issues(project_id,number,id,task) VALUES ('ops',1,?,'issue 1')",
            [&sibling],
        )?;
        store.install_destination(
            USER,
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
manual_check if "manual-check" in input.issue.labels
destination := {"kind":"any_user"} if manual_check
destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]} if not manual_check"#
                    .into(),
            },
        )?;
        let evaluate = |store: &mut Store, project, issue: &str| -> anyhow::Result<_> {
            let evaluation = store
                .next_destination(project)?
                .unwrap()
                .evaluate()
                .unwrap();
            assert_eq!(evaluation.issue().to_string(), issue);
            Ok(evaluation)
        };
        let initial = evaluate(&mut store, "default", &local)?;
        store.publish_destination("default", initial)?;
        let prior = evaluate(&mut store, "ops", &sibling)?;
        let stale = evaluate(&mut store, "ops", &sibling)?;
        store.publish_destination("ops", prior)?;
        let current =
            |store: &Store, issue| -> rusqlite::Result<Option<(String, i64, String)>> {
                store.db.query_row(
                "SELECT outcome,issue_version,decision_id FROM agent_routes WHERE issue_id=?",
                [issue],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).optional()
            };
        let baseline = current(&store, &local)?.unwrap();
        assert_eq!(baseline.0, "agent");
        let exits = |store: &Store| -> rusqlite::Result<Vec<i64>> {
            store
                .db
                .prepare("SELECT issue_version FROM activity WHERE issue_id=? AND kind='route_exited' ORDER BY sequence")?
                .query_map([&sibling], |r| r.get(0))?
                .collect()
        };
        assert!(exits(&store)?.is_empty());
        let (labels, changed) = store.change_issue_label(
            USER,
            "ops",
            "1",
            request(1, Operation::Add, "manual-check"),
        )?;
        assert!(changed);
        assert_eq!(labels.labels, ["manual-check"]);
        assert_eq!(exits(&store)?, [2]);
        assert!(current(&store, &sibling)?.is_none());
        store.publish_destination("ops", stale)?;
        assert!(current(&store, &sibling)?.is_none());
        assert_eq!(current(&store, &local)?, Some(baseline));

        let fresh = evaluate(&mut store, "ops", &sibling)?;
        store.publish_destination("ops", fresh)?;
        let route = current(&store, &sibling)?.unwrap();
        assert_eq!((route.0.as_str(), route.1), ("any_user", 2));
        assert!(
            !store
                .change_issue_label(USER, "ops", "1", request(2, Operation::Add, "manual-check"))?
                .1
        );
        assert_eq!(current(&store, &sibling)?, Some(route));
        assert_eq!(exits(&store)?, [2]);
        assert!(
            store
                .change_issue_label(
                    USER,
                    "ops",
                    "1",
                    request(2, Operation::Remove, "manual-check")
                )?
                .1
        );
        let reversed = evaluate(&mut store, "ops", &sibling)?;
        store.publish_destination("ops", reversed)?;
        assert_eq!(current(&store, &sibling)?.unwrap().0, "agent");
        assert_eq!(exits(&store)?, [2, 3]);
        Ok(())
    }
}
