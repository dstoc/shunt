//! Coarse, explicitly granted changes to public issues in one project.

use super::*;
use crate::integration_grant::Capability;

const PAGE_SIZE: i64 = 32;
pub(crate) const RESUME_TOKEN_LEN: usize = opaque_cursor::encoded_len::<8>();
const INVALID: Error = Error::Invalid("invalid issue changes checkpoint");
const PROJECT_PAGE: &str = "SELECT sequence,issue_id,kind FROM issue_change_log
     WHERE project_id=?1 AND sequence>?2 ORDER BY sequence LIMIT ?3";
const ISSUE_PAGE: &str = "SELECT sequence,issue_id,kind FROM issue_change_log
     WHERE project_id=?1 AND issue_id=?2 AND sequence>?3 ORDER BY sequence LIMIT ?4";

#[derive(Clone, Copy, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChangeKind {
    Created,
    Updated,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct IssueChange {
    issue_id: Uuid,
    kind: ChangeKind,
}

pub(crate) struct Subscription {
    principal: integration_keys::Principal,
    grant: Uuid,
    project: String,
    issue: Option<Uuid>,
    scope: Vec<u8>,
    pub(crate) after: i64,
    pub(crate) opened: Option<String>,
}

pub(crate) struct ChangeFrame {
    pub(crate) event: IssueChange,
    pub(crate) token: String,
    pub(crate) position: i64,
}

fn scope(
    db: &Connection,
    principal: integration_keys::Principal,
    grant: Uuid,
    project: &str,
    issue: Option<Uuid>,
) -> Result<Vec<u8>> {
    let deployment: Option<(String, String)> = db
        .query_row(
            "SELECT deployment_id,file_id FROM main.deployment_instance_binding WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let epoch: String = db.query_row(
        "SELECT routing_epoch FROM restore_control WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    Ok(serde_json::to_vec(&(
        deployment,
        epoch,
        principal.integration,
        principal.credential,
        grant,
        project,
        issue,
    ))?)
}

fn grant(
    tx: &Transaction<'_>,
    principal: integration_keys::Principal,
    project: &str,
) -> Result<external_project_grants::ProjectGrant> {
    external_project_grants::project_grant_for(tx, principal, project)?
        .filter(|current| {
            current
                .grant
                .capabilities
                .contains(&Capability::ReadActivity)
        })
        .ok_or(Error::Unauthorized)
}

fn seal(key: &ring::hmac::Key, scope: &[u8], sequence: i64) -> Result<String> {
    opaque_cursor::seal(key, scope, sequence.to_be_bytes()).ok_or(Error::InvalidActivity)
}

impl Store {
    pub(crate) fn open_integration_issue_changes(
        &self,
        key: &str,
        project: &str,
        reference: Option<&str>,
        resume: Option<&str>,
    ) -> Result<Subscription> {
        let tx = self.db.unchecked_transaction()?;
        // Authorize the project before the optional issue lookup.
        let principal =
            integration_keys::authorize(&tx, &self.keys, integration_keys::Proof::Bearer(key))?;
        let authorized = grant(&tx, principal, project)?;
        let issue = reference
            .map(|reference| transitions::resolve_integration_issue(&tx, project, reference))
            .transpose()?;
        if let Some(issue) = issue {
            let public: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM public_issue_birth WHERE issue_id=?)",
                [issue.to_string()],
                |row| row.get(0),
            )?;
            if !public {
                return Err(Error::Unauthorized);
            }
        }
        let grant = authorized.grant.grant_id;
        let scope = scope(&tx, principal, grant, project, issue)?;
        let high_water = activity::high_water(&tx)?;
        let seed = self.keys.issue_changes_cursor_seed();
        let (after, opened) = match resume {
            None => (high_water, Some(seal(&seed, &scope, high_water)?)),
            Some(token) => {
                let after = i64::from_be_bytes(
                    opaque_cursor::open::<8>(&seed, &scope, token).ok_or(INVALID)?,
                );
                if !(authorized.replay_floor..=high_water).contains(&after) {
                    return Err(INVALID);
                }
                (after, None)
            }
        };
        Ok(Subscription {
            principal,
            grant,
            project: project.to_owned(),
            issue,
            scope,
            after,
            opened,
        })
    }

    fn current_issue_changes(&self, tx: &Transaction<'_>, sub: &Subscription) -> Result<()> {
        // The current grant lookup also checks the exact credential identity.
        if grant(tx, sub.principal, &sub.project)?.grant.grant_id != sub.grant
            || scope(tx, sub.principal, sub.grant, &sub.project, sub.issue)? != sub.scope
        {
            return Err(Error::Unauthorized);
        }
        if let Some(issue) = sub.issue {
            issues::require_project_issue(tx, &sub.project, &issue.to_string())?;
        }
        Ok(())
    }

    pub(crate) fn check_integration_issue_changes(&self, sub: &Subscription) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        self.current_issue_changes(&tx, sub)
    }

    pub(crate) fn integration_issue_changes_page(
        &self,
        sub: &Subscription,
        after: i64,
    ) -> Result<Vec<ChangeFrame>> {
        let tx = self.db.unchecked_transaction()?;
        self.current_issue_changes(&tx, sub)?;
        let seed = self.keys.issue_changes_cursor_seed();
        let mut query = tx.prepare_cached(if sub.issue.is_some() {
            ISSUE_PAGE
        } else {
            PROJECT_PAGE
        })?;
        let mut rows = if let Some(issue) = sub.issue {
            query.query(params![sub.project, issue.to_string(), after, PAGE_SIZE])?
        } else {
            query.query(params![sub.project, after, PAGE_SIZE])?
        };
        let mut frames = Vec::new();
        while let Some(row) = rows.next()? {
            let position = row.get(0)?;
            let issue_id: String = row.get(1)?;
            let kind = match row
                .get_ref(2)?
                .as_str()
                .map_err(|_| Error::InvalidActivity)?
            {
                "created" => ChangeKind::Created,
                "updated" => ChangeKind::Updated,
                _ => return Err(Error::InvalidActivity),
            };
            frames.push(ChangeFrame {
                event: IssueChange {
                    issue_id: Uuid::parse_str(&issue_id).map_err(|_| Error::InvalidActivity)?,
                    kind,
                },
                token: seal(&seed, &sub.scope, position)?,
                position,
            });
        }
        Ok(frames)
    }
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let valid: bool = db.query_row(
        "WITH expected AS MATERIALIZED (
             SELECT project_id,sequence,issue_id,kind FROM public_issue_change_projection
         )
         SELECT NOT EXISTS(
             SELECT project_id,sequence,issue_id,kind FROM expected
             EXCEPT SELECT project_id,sequence,issue_id,kind FROM issue_change_log
         ) AND NOT EXISTS(
             SELECT project_id,sequence,issue_id,kind FROM issue_change_log
             EXCEPT SELECT project_id,sequence,issue_id,kind FROM expected
         )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(valid, "invalid public issue changes projection");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_contains_no_preapproval_run_or_related_activity() -> anyhow::Result<()> {
        let db = schema_reference()?;
        // Only this synthetic fixture omits unrelated run/execution rows.
        db.execute_batch(
            "PRAGMA foreign_keys=OFF;
             INSERT INTO issues(number,id,task,version) VALUES(1,'public','public',3);
             INSERT INTO issues(number,id,task,version,workflow_state,state_entry_version)
                VALUES(2,'pending','pending',2,NULL,NULL);
             INSERT INTO proposals(child,creator_run,request_id,initial_task,initial_links)
                VALUES('pending','fixture-run','fixture','pending','[]');
             INSERT INTO activity(kind,actor,issue_id,issue_version,workflow_state)
                SELECT 'issue_created','user','public',1,workflow_state FROM issues WHERE id='public';
             INSERT INTO activity(kind,actor,issue_id,run_id,issue_version)
                VALUES('issue_proposed','fixture-run','pending','fixture-run',1);
             INSERT INTO activity(kind,actor,issue_id,issue_version) VALUES
                ('issue_edited','user','pending',2),
                ('log_appended','fixture','public',2);",
        )?;

        // Neither a forged approval nor a mislabeled direct creation makes a
        // still-pending proposal part of the integration projection.
        for (kind, version) in [("proposal_approved", 2), ("issue_created", 1)] {
            db.execute_batch(
                "SAVEPOINT forged_birth;
                 UPDATE issues SET version=3,state_entry_version=3,workflow_state=(
                    SELECT d.initial FROM workflow_heads h JOIN workflow_definitions d ON d.revision=h.revision
                    WHERE h.id=issues.workflow_id
                 ) WHERE id='pending';",
            )?;
            db.execute(
                "INSERT INTO activity(kind,actor,issue_id,issue_version,workflow_state)
                 SELECT ?1,'user',id,?2,workflow_state FROM issues WHERE id='pending'",
                params![kind, version],
            )?;
            assert!(!db.query_row(
                "SELECT EXISTS(SELECT 1 FROM public_issue_birth WHERE issue_id='pending')",
                [],
                |r| r.get::<_, bool>(0),
            )?);
            db.execute(
                "INSERT INTO issue_change_log(project_id,sequence,issue_id,kind)
                 SELECT 'default',sequence,'pending','created' FROM activity
                 WHERE kind=? AND issue_id='pending'",
                [kind],
            )?;
            assert!(
                verify(&db)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid public issue changes projection")
            );
            db.execute_batch("ROLLBACK TO forged_birth; RELEASE forged_birth;")?;
        }
        db.execute_batch(
            "UPDATE proposals SET decision='approved',reviewer='user' WHERE child='pending';
             UPDATE issues SET version=3,state_entry_version=3,workflow_state=(
                SELECT d.initial FROM workflow_heads h JOIN workflow_definitions d ON d.revision=h.revision
                WHERE h.id=issues.workflow_id
             ) WHERE id='pending';
             INSERT INTO activity(kind,actor,issue_id,issue_version,workflow_state)
                SELECT 'proposal_approved','user',id,version,workflow_state FROM issues WHERE id='pending';
             INSERT INTO activity(kind,actor,issue_id,issue_version)
                VALUES('issue_edited','user','public',3);
             INSERT INTO activity_related(sequence,issue_id,kind,issue_version)
                SELECT sequence,'pending','blocker_completed',4 FROM activity
                WHERE issue_id='public' AND kind='issue_edited';",
        )?;
        let rows = db
            .prepare("SELECT issue_id,kind FROM issue_change_log ORDER BY sequence")?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            rows,
            [
                ("public".to_owned(), "created".to_owned()),
                ("pending".to_owned(), "created".to_owned()),
                ("public".to_owned(), "updated".to_owned()),
            ]
        );
        verify(&db)?;
        Ok(())
    }

    #[test]
    fn public_birth_seeks_rejections_by_issue() -> anyhow::Result<()> {
        let db = schema_reference()?;
        let explain = "EXPLAIN QUERY PLAN
            SELECT EXISTS(SELECT 1 FROM public_issue_birth WHERE issue_id=?)";
        let plan = db
            .prepare(explain)?
            .query_map(["fixture"], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let uses_rejection_index = plan.iter().any(|step| {
            step.starts_with("SEARCH reject ")
                && step.contains("rejected_issue_activity")
                && step.contains("issue_id=?")
        });
        assert!(uses_rejection_index, "{plan:?}");
        Ok(())
    }

    #[test]
    fn both_feeds_seek_an_index_starting_with_project() -> anyhow::Result<()> {
        let db = schema_reference()?;
        let detail = |sql: &str, parameters: &[&dyn rusqlite::ToSql]| -> anyhow::Result<String> {
            Ok(
                db.query_row(&format!("EXPLAIN QUERY PLAN {sql}"), parameters, |r| {
                    r.get(3)
                })?,
            )
        };
        let project = detail(PROJECT_PAGE, &[&"default", &0_i64, &PAGE_SIZE])?;
        assert!(
            project.contains("SEARCH") && project.contains("project_id=? AND sequence>?"),
            "{project}"
        );
        let issue = detail(ISSUE_PAGE, &[&"default", &"fixture", &0_i64, &PAGE_SIZE])?;
        assert!(
            issue.contains("SEARCH") && issue.contains("issue_changes_by_issue"),
            "{issue}"
        );
        Ok(())
    }
}
