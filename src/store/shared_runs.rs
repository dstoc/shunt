//! Project grants expose only public run dimensions and normalized counters.
use super::*;
use crate::{integration_grant::Capability, usage_export::ExportUsage};
use external_project_grants::ProjectGrant;
use serde::Serialize;

const PAGE: usize = 32;
const INVALID_CURSOR: Error =
    Error::Invalid("invalid shared run cursor for this project and query");

// Only approved server-owned dimensions enter these projections. Do not add
// the launch/receipt, raw usage, identities, diagnostics or process logs.
#[derive(Serialize, ts_rs::TS)]
pub(crate) struct SharedRun {
    run_id: String,
    workflow_id: String,
    state_id: String,
    model: String,
    effort: String,
    status: RunStatus,
    registered_at: i64,
    started_at: Option<i64>,
    settled_at: Option<i64>,
}

#[derive(Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
enum RunStatus {
    Assigned,
    Running,
    Finished,
    Cancelled,
    Interrupted,
    NotStarted,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct SharedRunPage {
    items: Vec<SharedRun>,
    next_cursor: Option<String>,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct SharedRunDetail {
    #[serde(flatten)]
    run: SharedRun,
    claims: Vec<SharedClaim>,
    claims_truncated: bool,
}

#[derive(Serialize, ts_rs::TS)]
struct SharedClaim {
    issue_id: String,
    number: i64,
    outcome: Option<String>,
}

#[derive(Serialize, ts_rs::TS)]
struct Counters {
    #[ts(type = "number | null")]
    input_tokens: Option<u64>,
    #[ts(type = "number | null")]
    output_tokens: Option<u64>,
    #[ts(type = "number | null")]
    cache_read_tokens: Option<u64>,
    #[ts(type = "number | null")]
    cache_write_tokens: Option<u64>,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct SharedUsage {
    run_id: String,
    model: String,
    effort: String,
    settled_at: i64,
    counters: Option<Counters>,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct SharedUsagePage {
    items: Vec<SharedUsage>,
    next_cursor: Option<String>,
}

fn authorize(
    tx: &Transaction<'_>,
    keys: &Keys,
    key: &str,
    project: &str,
    capability: Capability,
) -> Result<ProjectGrant> {
    let principal = integration_keys::authorize(tx, keys, integration_keys::Proof::Bearer(key))?;
    external_project_grants::project_grant_for(tx, principal, project)?
        .filter(|scope| scope.grant.capabilities.contains(&capability))
        .ok_or(Error::Unauthorized)
}

fn cursor_scope(
    tx: &Transaction<'_>,
    scope: &ProjectGrant,
    project: &str,
    window: Option<(i64, i64)>,
) -> Result<Vec<u8>> {
    let deployment: Option<(String, String, String)> = tx
        .query_row(
            "SELECT deployment_id,file_id,instance_id FROM deployment_instance_binding WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let epoch: String = tx.query_row(
        "SELECT routing_epoch FROM restore_control WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    Ok(serde_json::to_vec(&(
        deployment,
        epoch,
        project,
        scope.grant.grant_id,
        scope.principal.credential,
        window,
    ))?)
}

const RUN_SELECT: &str =
    "r.id,r.agent_workflow,r.agent_state,json_extract(r.launch,'$.model'),
     json_extract(r.launch,'$.effort'),r.execution_id IS NOT NULL,r.finish IS NOT NULL,
     r.recovery,registration.timestamp,
     (SELECT timestamp FROM activity WHERE run_id=r.id AND kind='agent_started' ORDER BY sequence LIMIT 1),
     r.settlement_timestamp";

fn read_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<SharedRun> {
    let started: bool = row.get(5)?;
    let finished: bool = row.get(6)?;
    let recovery: Option<String> = row.get(7)?;
    let status = match recovery.as_deref() {
        Some("cancelled" | "cancelled_before_start") => RunStatus::Cancelled,
        Some("interrupted") => RunStatus::Interrupted,
        Some(_) => RunStatus::NotStarted,
        None if finished => RunStatus::Finished,
        None if started => RunStatus::Running,
        None => RunStatus::Assigned,
    };
    Ok(SharedRun {
        run_id: row.get(0)?,
        workflow_id: row.get(1)?,
        state_id: row.get(2)?,
        model: row.get(3)?,
        effort: row.get(4)?,
        status,
        registered_at: row.get(8)?,
        started_at: row.get(9)?,
        settled_at: row.get(10)?,
    })
}

impl Store {
    pub(crate) fn shared_run_page(
        &mut self,
        key: &str,
        project: &str,
        cursor: Result<Option<String>>,
    ) -> Result<SharedRunPage> {
        let tx = self.db.transaction()?;
        let grant = authorize(&tx, &self.keys, key, project, Capability::ReadRuns)?;
        let scope = cursor_scope(&tx, &grant, project, None)?;
        let seed = self.keys.shared_runs_cursor_seed();
        let high = activity::high_water(&tx)?;
        let (through, after) = match cursor? {
            Some(token) => {
                let bytes =
                    opaque_cursor::open::<16>(&seed, &scope, &token).ok_or(INVALID_CURSOR)?;
                let through = i64::from_be_bytes(bytes[..8].try_into().expect("eight bytes"));
                let after = i64::from_be_bytes(bytes[8..].try_into().expect("eight bytes"));
                if after <= 0 || after > through || through > high {
                    return Err(INVALID_CURSOR);
                }
                (through, after)
            }
            None => (high, 0),
        };
        let mut statement = tx.prepare_cached(&shared_run_page_sql())?;
        let mut rows = statement.query(params![project, after, through, PAGE + 1])?;
        let mut items = Vec::new();
        let mut last_sequence: i64 = 0;
        let mut next_cursor = None;
        while let Some(row) = rows.next()? {
            if items.len() == PAGE {
                let mut record = [0; 16];
                record[..8].copy_from_slice(&through.to_be_bytes());
                record[8..].copy_from_slice(&last_sequence.to_be_bytes());
                next_cursor =
                    Some(opaque_cursor::seal(&seed, &scope, record).ok_or(Error::InvalidActivity)?);
                break;
            }
            items.push(read_run(row)?);
            last_sequence = row.get(11)?;
        }
        Ok(SharedRunPage { items, next_cursor })
    }

    pub(crate) fn shared_run_detail(
        &mut self,
        key: &str,
        project: &str,
        run: &str,
    ) -> Result<SharedRunDetail> {
        let tx = self.db.transaction()?;
        authorize(&tx, &self.keys, key, project, Capability::ReadRuns)?;
        let id = Uuid::parse_str(run)
            .map_err(|_| Error::Missing)?
            .to_string();
        let run = tx.query_row(
            &format!("SELECT {RUN_SELECT} FROM runs r
                      JOIN activity registration INDEXED BY shared_run_registration ON registration.run_id=r.id
                      WHERE r.id=?1 AND r.agent_project=?2 AND r.issue_id IS NULL
                        AND registration.kind='agent_registered' AND registration.project_id=r.agent_project"),
            params![id, project],
            read_run,
        ).optional()?.ok_or(Error::Missing)?;
        let mut statement = tx.prepare_cached(
            "SELECT i.id,i.number,c.outcome FROM claims c INDEXED BY claims_by_run
             CROSS JOIN issues i ON i.id=c.issue_id AND i.project_id=?2
             WHERE c.run_id=?1 ORDER BY c.issue_id,c.state_entry,c.id LIMIT ?3",
        )?;
        let mut claims = statement
            .query_map(params![id, project, PAGE + 1], |r| {
                Ok(SharedClaim {
                    issue_id: r.get(0)?,
                    number: r.get(1)?,
                    outcome: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let claims_truncated = claims.len() > PAGE;
        claims.truncate(PAGE);
        Ok(SharedRunDetail {
            run,
            claims,
            claims_truncated,
        })
    }

    pub(crate) fn shared_usage_page(
        &mut self,
        key: &str,
        project: &str,
        query: Result<ExportUsage>,
    ) -> Result<SharedUsagePage> {
        let tx = self.db.transaction()?;
        let grant = authorize(&tx, &self.keys, key, project, Capability::ReadUsage)?;
        let q = query?;
        if q.since >= q.until {
            return Err(Error::Invalid("usage export requires since before until"));
        }
        let scope = cursor_scope(&tx, &grant, project, Some((q.since, q.until)))?;
        let seed = self.keys.shared_runs_cursor_seed();
        let high = activity::high_water(&tx)?;
        let (through, after_time, after_sequence, after_id) = match q.cursor.as_deref() {
            None => (high, q.since, 0, String::new()),
            Some(token) => {
                let bytes =
                    opaque_cursor::open::<40>(&seed, &scope, token).ok_or(INVALID_CURSOR)?;
                let integer =
                    |i: usize| i64::from_be_bytes(bytes[i..i + 8].try_into().expect("eight bytes"));
                let fields = (integer(0), integer(8), integer(16));
                if !(q.since..q.until).contains(&fields.1)
                    || fields.2 <= 0
                    || fields.2 > fields.0
                    || fields.0 > high
                {
                    return Err(INVALID_CURSOR);
                }
                let uuid = Uuid::from_bytes(bytes[24..].try_into().expect("sixteen bytes"));
                (fields.0, fields.1, fields.2, uuid.to_string())
            }
        };
        let mut statement = tx.prepare_cached(&shared_usage_page_sql())?;
        let mut rows = statement.query(params![
            project,
            after_time,
            after_sequence,
            after_id,
            q.until,
            through,
            PAGE + 1
        ])?;
        let mut items = Vec::new();
        let mut last_sequence: i64 = 0;
        let mut next_cursor = None;
        while let Some(row) = rows.next()? {
            if items.len() == PAGE {
                let last: &SharedUsage = items.last().ok_or(Error::InvalidActivity)?;
                let mut record = [0; 40];
                record[..8].copy_from_slice(&through.to_be_bytes());
                record[8..16].copy_from_slice(&last.settled_at.to_be_bytes());
                record[16..24].copy_from_slice(&last_sequence.to_be_bytes());
                record[24..].copy_from_slice(parse_id(&last.run_id)?.as_bytes());
                next_cursor =
                    Some(opaque_cursor::seal(&seed, &scope, record).ok_or(Error::InvalidActivity)?);
                break;
            }
            items.push(read_usage(row)?);
            last_sequence = row.get(9)?;
        }
        Ok(SharedUsagePage { items, next_cursor })
    }

    pub(crate) fn shared_usage_detail(
        &mut self,
        key: &str,
        project: &str,
        run: &str,
    ) -> Result<SharedUsage> {
        let tx = self.db.transaction()?;
        authorize(&tx, &self.keys, key, project, Capability::ReadUsage)?;
        let id = Uuid::parse_str(run)
            .map_err(|_| Error::Missing)?
            .to_string();
        let mut statement = tx.prepare_cached(&format!(
            "SELECT {USAGE_SELECT} FROM runs r
             WHERE r.id=?1 AND r.agent_project=?2 AND r.issue_id IS NULL AND r.settlement_sequence IS NOT NULL"
        ))?;
        let mut rows = statement.query(params![id, project])?;
        read_usage(rows.next()?.ok_or(Error::Missing)?)
    }
}

// The registration event already owns this durable sequence. Seek its
// project index directly, not the UUID order of runs created after page one.
fn shared_run_page_sql() -> String {
    format!(
        "SELECT {RUN_SELECT},registration.sequence
         FROM activity registration INDEXED BY project_run_registration
         CROSS JOIN runs r ON r.id=registration.run_id AND r.agent_project=registration.project_id
         WHERE registration.kind='agent_registered' AND registration.project_id=?1
           AND registration.sequence>?2 AND registration.sequence<=?3 AND r.issue_id IS NULL
         ORDER BY registration.sequence LIMIT ?4"
    )
}

/// Registration events are the project page index, not a separate audit.
/// Every state-agent run needs its registration. Legacy issue-bound runs do not.
/// Refuse missing, detached, misattributed, or duplicate registrations on load.
pub(crate) fn verify_registration_projects(db: &Connection) -> anyhow::Result<()> {
    let invalid: bool = db.query_row(
        "SELECT EXISTS(
            SELECT r.id FROM runs r
            WHERE r.issue_id IS NULL AND NOT EXISTS(
                SELECT 1 FROM activity a INDEXED BY shared_run_registration
                WHERE a.kind='agent_registered' AND a.run_id=r.id
            )
            UNION ALL
            SELECT a.run_id FROM activity a INDEXED BY shared_run_registration
            LEFT JOIN runs r ON r.id=a.run_id
            WHERE a.kind='agent_registered'
            GROUP BY a.run_id
            HAVING count(*)<>1 OR max(r.agent_project IS NULL OR a.project_id IS NOT r.agent_project)
        )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(!invalid, "invalid agent registration project witness");
    Ok(())
}

fn shared_usage_page_sql() -> String {
    // The tuple already supplies the timestamp's lower bound. Repeating it
    // as a scalar makes SQLite scan the skipped prefix of a dense second.
    format!(
        "SELECT {USAGE_SELECT},r.settlement_sequence FROM runs r INDEXED BY shared_project_usage
             WHERE r.agent_project=?1 AND r.issue_id IS NULL AND r.settlement_sequence IS NOT NULL
               AND r.settlement_timestamp<?5
               AND (r.settlement_timestamp,r.settlement_sequence,r.id)>(?2,?3,?4)
               AND r.settlement_sequence<=?6
             ORDER BY r.settlement_timestamp,r.settlement_sequence,r.id LIMIT ?7"
    )
}

const USAGE_SELECT: &str =
    "r.id,json_extract(r.launch,'$.model'),json_extract(r.launch,'$.effort'),r.settlement_timestamp,
     json_extract(r.receipt,'$.usage.scope') IN ('agent_run','per_attempt'),
     r.receipt -> '$.usage.input_tokens',r.receipt -> '$.usage.output_tokens',
     r.receipt -> '$.usage.cache_read_tokens',r.receipt -> '$.usage.cache_write_tokens'";

fn read_usage(row: &rusqlite::Row<'_>) -> Result<SharedUsage> {
    let count = |index| -> Result<Option<u64>> {
        // The -> operator retains JSON's exact uint64 text, including values
        // above SQLite's signed integer range.
        Ok(row
            .get::<_, Option<String>>(index)?
            .and_then(|value| value.parse::<u64>().ok()))
    };
    Ok(SharedUsage {
        run_id: row.get(0)?,
        model: row.get(1)?,
        effort: row.get(2)?,
        settled_at: row.get(3)?,
        counters: if row.get::<_, Option<bool>>(4)?.unwrap_or(false) {
            Some(Counters {
                input_tokens: count(5)?,
                output_tokens: count(6)?,
                cache_read_tokens: count(7)?,
                cache_write_tokens: count(8)?,
            })
        } else {
            None
        },
    })
}

#[cfg(test)]
mod tests {
    use super::super::recovery_tests::Fixture;
    use super::*;
    use crate::integration_grant::{Capabilities, DesiredGrant};
    use crate::integration_key::{Change, Mutation, Operation};

    const OWNER: &str = "test-user";
    const PROJECT: &str = "default";
    const PEER: &str = "sibling";
    const PRIVATE: &str = "never-return-private-data";

    fn credential(
        store: &mut Store,
        name: &str,
        capabilities: &[Capability],
        projects: &[&str],
    ) -> anyhow::Result<String> {
        let Mutation::Provisioned(created) = store.change_integration_key(
            OWNER,
            name,
            Change {
                expected: None,
                operation: Operation::Register,
            },
        )?
        else {
            anyhow::bail!("expected credential");
        };
        set_grant(store, name, capabilities, projects)?;
        Ok(created.bearer)
    }

    fn set_grant(
        store: &mut Store,
        name: &str,
        capabilities: &[Capability],
        projects: &[&str],
    ) -> anyhow::Result<()> {
        let version = store.external_project_grant(OWNER, name)?.version;
        store.set_external_project_grant(
            OWNER,
            name,
            version,
            DesiredGrant::Selected {
                project_ids: projects.iter().copied().map(str::to_owned).collect(),
                capabilities: capabilities.iter().copied().collect::<Capabilities>(),
            },
        )?;
        Ok(())
    }

    fn run(store: &Store, project: &str, n: usize, other_owner: bool) -> anyhow::Result<String> {
        let id = format!("00000000-0000-4000-8000-{n:012}");
        let owner = if other_owner { "some-member" } else { "user" };
        let registration = store.db.execute(
            "INSERT INTO runs(id,agent_launch_request,agent_workflow,agent_state,agent_project,runner,
                              seed_id,runner_user,launch,execution_id,agent_activity_cutoff,owner_deadline,
                              assignment_deadline,finish,receipt)
             SELECT ?1,?1,h.id,d.initial,p.id,t.id,t.seed_id,t.owner,?2,?1,0,2000,2000,'{}',?3
             FROM projects p JOIN workflow_heads h ON h.id=p.default_workflow_id
             JOIN workflow_definitions d ON d.revision=h.revision
             JOIN runners t ON t.owner=?4 WHERE p.id=?5",
            params![id, json!({"model":"configured-model","effort":"high","harness":PRIVATE,
                              "run_key":PRIVATE,"context":{"instructions":PRIVATE}}).to_string(),
              json!({"outcome":"completed","process":{"failure":PRIVATE},"usage":{
                  "scope": if n == 1 { "cumulative_provider_total" } else { "agent_run" },
                  "input_tokens":u64::MAX,"output_tokens":7,"cache_read_tokens":null,
                  "reporter":PRIVATE,"reported_model":PRIVATE,"raw":{"cost":PRIVATE}
              }}).to_string(), owner, project],
        )?;
        assert_eq!(registration, 1);
        store.db.execute(
            "INSERT INTO activity(kind,actor,run_id,timestamp,project_id) VALUES
                ('agent_registered',(SELECT runner FROM runs WHERE id=?1),?1,101,?2),
                ('agent_started',?1,?1,102,NULL),('run_finished',?1,?1,103,NULL)",
            params![id, project],
        )?;
        let settled = store.db.last_insert_rowid();
        store.db.execute(
            "UPDATE runs SET settlement_timestamp=103,settlement_sequence=?2 WHERE id=?1",
            params![id, settled],
        )?;
        Ok(id)
    }

    fn usage_query(cursor: Option<String>) -> Result<ExportUsage> {
        Ok(ExportUsage {
            since: 10,
            until: 200,
            cursor,
        })
    }

    #[test]
    fn shared_project_observability_binds_scope_and_excludes_private_usage() -> anyhow::Result<()> {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.owner_create_project(
            OWNER,
            crate::project_pause::CreateProject {
                id: PEER.into(),
                name: "Sibling".into(),
                workflow_id: definitions::STARTER_WORKFLOW,
                workflow_revision: WORKFLOW_REVISION,
            },
        )?;
        let member = store.db.transaction()?;
        member.execute(
            "INSERT INTO activity(kind,actor,member_id) VALUES('member_granted','user','some-member')", [],
        )?;
        member.execute(
            "INSERT INTO instance_users(id,active,grant_sequence) VALUES('some-member',1,last_insert_rowid())",
            [],
        )?;
        member.commit()?;
        store.db.execute(
            "INSERT INTO runners(id,name,owner,seed_id)
             SELECT ?1,?1,'some-member',seed_id FROM runners WHERE owner='user'",
            [PRIVATE],
        )?;
        store.db.execute(
            "INSERT INTO runner_credentials(runner,generation,locator,verifier) VALUES(?1,1,zeroblob(32),zeroblob(32))",
            [PRIVATE],
        )?;
        let read_runs = credential(
            &mut store,
            "read-runs-fixture",
            &[Capability::ReadRuns],
            &[PROJECT, PEER],
        )?;
        let read_usage = credential(
            &mut store,
            "read-usage-fixture",
            &[Capability::ReadUsage],
            &[PROJECT, PEER],
        )?;
        let cumulative = run(&store, PROJECT, 1, false)?;
        let first = run(&store, PROJECT, 2, true)?;
        let sibling = run(&store, PEER, 100, true)?;
        let owned = super::super::recovery_tests::issue(&mut store);
        let foreign = store
            .create_in_project(
                PEER,
                CreateIssue {
                    workflow_id: None,
                    request_id: Uuid::new_v4(),
                    title: PRIVATE.into(),
                    description: None,
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )?
            .issue_id;
        // Include one valid claim and one cross-project row as a projection
        // defense test. The mutation paths never produce the latter.
        for issue in [owned, foreign] {
            store.db.execute(
                "INSERT INTO claims(id,run_id,issue_id,state_entry,observed_version,request_id,outcome)
                 VALUES(?1,?2,?3,1,1,?1,'revoked')",
                params![Uuid::new_v4().to_string(), first, issue.to_string()],
            )?;
        }
        for i in 3..=PAGE + 2 {
            run(&store, PROJECT, i, i % 2 == 1)?;
        }
        verify_registration_projects(&store.db)?;
        for mismatched in [None, Some(PEER)] {
            let tx = store.db.transaction()?;
            // Simulate corruption that bypassed the activity shape check.
            tx.pragma_update(None, "ignore_check_constraints", true)?;
            tx.execute(
                "UPDATE activity SET project_id=?1 WHERE kind='agent_registered' AND run_id=?2",
                params![mismatched, first],
            )?;
            tx.pragma_update(None, "ignore_check_constraints", false)?;
            assert!(
                verify_registration_projects(&tx)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid agent registration project witness")
            );
            tx.rollback()?;
        }
        // Default-project history is indexed too. Dropping its only
        // registration is corruption, not an empty history result.
        let tx = store.db.transaction()?;
        tx.execute(
            "DELETE FROM activity WHERE kind='agent_registered' AND run_id=?1",
            [&first],
        )?;
        assert!(
            verify_registration_projects(&tx)
                .unwrap_err()
                .to_string()
                .contains("invalid agent registration project witness")
        );
        tx.rollback()?;
        let list = store.shared_run_page(&read_runs, PROJECT, Ok(None))?;
        let cursor = list.next_cursor.clone().expect("extra page");
        assert_eq!(list.items.len(), PAGE);
        assert_eq!(list.items[1].run_id, first);
        assert_eq!(list.items[1].registered_at, 101);
        assert_eq!(list.items[1].started_at, Some(102));
        assert!(matches!(
            store.shared_run_page(&read_runs, PEER, Ok(Some(cursor.clone()))),
            Err(Error::Invalid(_))
        ));
        let shared = serde_json::to_value(store.shared_run_detail(&read_runs, PROJECT, &first)?)?;
        assert_eq!(shared["status"], "finished");
        assert_eq!(shared["model"], "configured-model");
        assert_eq!(shared["settled_at"], 103);
        assert_eq!(
            shared["claims"],
            json!([{"issue_id":owned,"number":1,"outcome":"revoked"}])
        );
        assert!(!shared.to_string().contains(PRIVATE));
        for private in [
            "runner",
            "receipt",
            "usage",
            "logs",
            "execution_id",
            "request_id",
            "context",
        ] {
            assert!(shared.get(private).is_none(), "{private} leaked");
        }
        assert!(matches!(
            store.shared_run_detail(&read_runs, PROJECT, &sibling),
            Err(Error::Missing)
        ));
        assert!(matches!(
            store.shared_run_detail(&read_runs, PROJECT, &Uuid::new_v4().to_string()),
            Err(Error::Missing)
        ));
        assert!(matches!(
            store.shared_run_detail(&read_usage, PROJECT, &first),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            store.shared_usage_detail(&read_runs, PROJECT, &first),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            store.shared_usage_detail(&read_usage, PROJECT, &sibling),
            Err(Error::Missing)
        ));
        assert!(
            store
                .shared_usage_detail(&read_usage, PROJECT, &cumulative)?
                .counters
                .is_none()
        );
        let shared_usage =
            serde_json::to_value(store.shared_usage_detail(&read_usage, PROJECT, &first)?)?;
        assert_eq!(
            shared_usage["counters"]["input_tokens"].as_u64(),
            Some(u64::MAX)
        );
        assert_eq!(shared_usage["counters"]["output_tokens"], 7);
        assert!(shared_usage["counters"]["cache_read_tokens"].is_null());
        assert!(!shared_usage.to_string().contains(PRIVATE));
        for private in [
            "runner",
            "reported_model",
            "reporter",
            "raw",
            "cumulative_provider_total",
            "claims",
            "status",
        ] {
            assert!(shared_usage.get(private).is_none(), "{private} leaked");
        }
        let usage = store.shared_usage_page(&read_usage, PROJECT, usage_query(None))?;
        assert_eq!(usage.items.len(), PAGE);
        assert_eq!(usage.items[1].run_id, first);
        let usage_cursor = usage.next_cursor.expect("extra page");
        assert!(matches!(
            store.shared_usage_page(&read_usage, PEER, usage_query(Some(usage_cursor.clone()))),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            store.shared_usage_page(
                &read_usage,
                PROJECT,
                Ok(ExportUsage {
                    since: 11,
                    until: 200,
                    cursor: Some(usage_cursor.clone())
                })
            ),
            Err(Error::Invalid(_))
        ));
        // Same-time insertions do not slip into either existing cursor window.
        run(&store, PROJECT, PAGE + 3, false)?;
        let tail = store.shared_run_page(&read_runs, PROJECT, Ok(Some(cursor.clone())))?;
        assert_eq!(tail.items.len(), 2);
        assert!(tail.next_cursor.is_none());
        assert_eq!(
            store
                .shared_usage_page(&read_usage, PROJECT, usage_query(Some(usage_cursor)))?
                .items
                .len(),
            2
        );
        store.set_project_pickup(
            OWNER,
            Some(PEER),
            crate::project_pause::SetPickup {
                base_revision: 1,
                paused: true,
            },
        )?;
        assert!(
            store
                .set_project_archived(OWNER, Some(PEER), 1, true)?
                .0
                .archived
        );
        assert_eq!(
            store
                .shared_run_detail(&read_runs, PEER, &sibling)?
                .run
                .run_id,
            sibling
        );
        assert_eq!(
            store
                .shared_usage_detail(&read_usage, PEER, &sibling)?
                .run_id,
            sibling
        );
        set_grant(
            &mut store,
            "read-runs-fixture",
            &[Capability::ReadRuns],
            &[PROJECT],
        )?;
        assert!(matches!(
            store.shared_run_page(&read_runs, PEER, Ok(None)),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            store.shared_run_page(&read_runs, PROJECT, Ok(Some(cursor))),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            store.shared_run_page("sk-she-not-issued", PROJECT, Ok(None)),
            Err(Error::Unauthorized)
        ));
        let name = "read-usage-fixture";
        let cursor = store
            .shared_usage_page(&read_usage, PROJECT, usage_query(None))?
            .next_cursor;
        let prior = store.integration_key(OWNER, name)?.version;
        let Mutation::Provisioned(rotated) = store.change_integration_key(
            OWNER,
            name,
            Change {
                expected: Some(prior),
                operation: Operation::Rotate,
            },
        )?
        else {
            anyhow::bail!("expected replacement credential")
        };
        assert!(matches!(
            store.shared_usage_detail(&read_usage, PROJECT, &first),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            store.shared_usage_page(&rotated.bearer, PROJECT, usage_query(cursor)),
            Err(Error::Invalid(_))
        ));
        assert_eq!(
            store
                .shared_usage_detail(&rotated.bearer, PROJECT, &first)?
                .run_id,
            first
        );
        store.change_integration_key(
            OWNER,
            name,
            Change {
                expected: Some(rotated.view.version),
                operation: Operation::Revoke,
            },
        )?;
        assert!(matches!(
            store.shared_usage_detail(&rotated.bearer, PROJECT, &first),
            Err(Error::Unauthorized)
        ));
        Ok(())
    }
}

#[cfg(test)]
mod seek_tests {
    use super::*;
    use rusqlite::StatementStatus;

    #[test]
    fn shared_usage_seek_is_bounded_at_the_end_of_a_dense_second() -> anyhow::Result<()> {
        let fixture = super::super::recovery_tests::Fixture::new();
        let store = fixture.open();
        store.db.execute(
            "WITH RECURSIVE numbers(n) AS (
                SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<12000
             )
             INSERT INTO runs(id,agent_launch_request,agent_workflow,agent_state,agent_project,runner,seed_id,launch,
                    assignment_deadline,recovery,settlement_timestamp,settlement_sequence)
             SELECT printf('00000000-0000-4000-8000-%012d',n),
                 printf('request-%d',n),h.id,d.initial,p.id,(SELECT id FROM runners),(SELECT seed_id FROM runners),
                 '{\"model\":\"local-command\",\"effort\":\"fixed\"}',0,'launch_timeout',100,n
             FROM numbers CROSS JOIN projects p
             JOIN workflow_heads h ON h.id=p.default_workflow_id
             JOIN workflow_definitions d ON d.revision=h.revision WHERE p.id='default'",
            [],
        )?;
        for after in [4_i64, 11_900] {
            let mut statement = store.db.prepare(&shared_usage_page_sql())?;
            let id = format!("00000000-0000-4000-8000-{after:012}");
            let mut rows =
                statement.query(params!["default", 100, after, id, 101, 12000, PAGE + 1])?;
            for expected in after + 1..=after + i64::try_from(PAGE)? + 1 {
                let row = rows.next()?.expect("full page");
                assert_eq!(row.get::<_, i64>(9)?, expected);
            }
            assert!(rows.next()?.is_none());
            drop(rows);
            let steps = statement.get_status(StatementStatus::VmStep);
            assert!(steps < 8_000, "page after {after} took {steps} VM steps");
        }
        Ok(())
    }
}

#[cfg(test)]
mod registration_seek_tests {
    use super::*;
    use rusqlite::StatementStatus;

    #[test]
    fn run_list_seek_does_not_scan_registrations_after_captured_high_water() -> anyhow::Result<()> {
        let fixture = super::super::recovery_tests::Fixture::new();
        let store = fixture.open();
        store.db.execute(
            "WITH RECURSIVE numbers(n) AS (
                SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<12000
             )
             INSERT INTO runs(id,agent_launch_request,agent_workflow,agent_state,agent_project,runner,seed_id,launch,
                    assignment_deadline,recovery)
             SELECT printf('00000000-0000-4000-8000-%012d',n),printf('request-%d',n),
                 h.id,d.initial,p.id,(SELECT id FROM runners),(SELECT seed_id FROM runners),
                 '{\"model\":\"local-command\",\"effort\":\"fixed\"}',0,'launch_timeout'
             FROM numbers CROSS JOIN projects p
             JOIN workflow_heads h ON h.id=p.default_workflow_id
             JOIN workflow_definitions d ON d.revision=h.revision WHERE p.id='default'",
            [],
        )?;
        let base = activity::high_water(&store.db)?;
        store.db.execute(
            "INSERT INTO activity(kind,actor,run_id,project_id)
             SELECT 'agent_registered',runner,id,agent_project FROM runs ORDER BY id",
            [],
        )?;
        let mut statement = store.db.prepare(&shared_run_page_sql())?;
        let mut rows = statement.query(params!["default", base + 31, base + 32, PAGE + 1])?;
        assert_eq!(
            rows.next()?
                .expect("remaining registration")
                .get::<_, i64>(11)?,
            base + 32
        );
        assert!(rows.next()?.is_none());
        drop(rows);
        let steps = statement.get_status(StatementStatus::VmStep);
        assert!(steps < 1_000, "tail page took {steps} VM steps");
        Ok(())
    }
}
