//! Direct-owner controls for active agent runs and their claims.
use super::*;
use rusqlite::TransactionBehavior;

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct ActiveAgentRun {
    run_id: String,
    project_id: String,
    workflow: String,
    state: String,
    runner: String,
    model: String,
    effort: String,
    status: ActiveAgentStatus,
}

#[derive(serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
enum ActiveAgentStatus {
    Assigned,
    Running,
    StopPending,
}

#[derive(serde::Serialize, ts_rs::TS)]
#[serde(untagged)]
pub(crate) enum AgentListEntry {
    Run(ActiveAgentRun),
    ProfileCooldown(ProfileCooldown),
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct ProfileCooldown {
    status: CooldownStatus,
    runner: Uuid,
    profile: String,
    reason: &'static str,
    retry_at: i64,
}

#[derive(serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
enum CooldownStatus {
    BackingOff,
}

impl Store {
    pub(crate) fn list_active_agents(&self, key: &str) -> Result<Vec<AgentListEntry>> {
        let backoffs = self.profile_backoff.lock()?;
        let principal = execution_access::direct_principal(&self.db, &self.keys, key)?;
        // Match the partial slot index, which bounds this read to all
        // occupied slots even when the runs table contains unbounded settled history.
        // An admitted execution already owes a stop report. Show the hold as its
        // status only after the run settles.
        let mut query = self.db.prepare(
            "SELECT id,agent_project,agent_workflow,agent_state,runner,
                    json_extract(launch,'$.model'),json_extract(launch,'$.effort'),
                    execution_id IS NOT NULL,
                    (finish IS NOT NULL OR recovery IS NOT NULL) AND stop_pending=1
             FROM runs INDEXED BY charged_runner_slots
             WHERE issue_id IS NULL
               AND ((finish IS NULL AND recovery IS NULL) OR stop_pending=1)
               AND runner IN (SELECT id FROM runners WHERE owner=?)
             ORDER BY runner,id",
        )?;
        let runs = query.query_map([principal.id()], |row| {
            let status = if row.get::<_, bool>(8)? {
                ActiveAgentStatus::StopPending
            } else if row.get::<_, bool>(7)? {
                ActiveAgentStatus::Running
            } else {
                ActiveAgentStatus::Assigned
            };
            Ok(ActiveAgentRun {
                run_id: row.get(0)?,
                project_id: row.get(1)?,
                workflow: row.get(2)?,
                state: row.get(3)?,
                runner: row.get(4)?,
                model: row.get(5)?,
                effort: row.get(6)?,
                status,
            })
        })?;
        let mut entries = runs
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(AgentListEntry::Run)
            .collect::<Vec<_>>();
        let mut runners = self
            .db
            .prepare("SELECT id FROM runners WHERE owner=? ORDER BY id")?;
        let now = self.runner_backoff_now();
        for row in runners.query_map([principal.id()], |row| row.get::<_, String>(0))? {
            let runner = parse_id(&row?)?;
            for (profile, retry_at) in backoffs.active(runner, now) {
                entries.push(AgentListEntry::ProfileCooldown(ProfileCooldown {
                    status: CooldownStatus::BackingOff,
                    runner,
                    profile: profile.to_owned(),
                    reason: "failed_before_claim",
                    retry_at,
                }));
            }
        }
        Ok(entries)
    }

    pub(crate) fn cancel_agent(&mut self, key: &str, run: Uuid) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let principal = execution_access::direct_principal(&tx, &self.keys, key)?;
        let id = run.to_string();
        let (recovery, finished): (Option<String>, bool) = tx
            .query_row(
                "SELECT recovery,finish IS NOT NULL FROM runs
                 WHERE id=? AND issue_id IS NULL AND runner IN (SELECT id FROM runners WHERE owner=?)",
                params![id,principal.id()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        if recovery.as_deref() == Some("cancelled") {
            return Ok(());
        }
        if finished || recovery.is_some() {
            return Err(Error::Conflict("agent run is already settled"));
        }

        cancel_active_run(&tx, &id, principal.id())?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn revoke_claim<'a>(
        &mut self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        claim: Uuid,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let principal = execution_access::direct_principal(&tx, &self.keys, key)?;
        let id = claim.to_string();
        let issue = issue.into().resolve(&tx, project)?;
        let (outcome, current, revoked_by_owner, version): (Option<String>, bool, bool, i64) = tx
            .query_row(
                "SELECT c.outcome,c.state_entry IS i.state_entry_version,
                    EXISTS(SELECT 1 FROM activity a WHERE a.claim_id=c.id
                           AND a.issue_id=c.issue_id AND a.run_id=c.run_id
                           AND a.kind='claim_revoked' AND a.actor=?4),i.version
                 FROM claims c JOIN issues i ON i.id=c.issue_id
                 JOIN runs r ON r.id=c.run_id AND r.agent_project=i.project_id
                 WHERE c.id=?1 AND i.id=?2 AND i.project_id=?3",
                params![
                    id,
                    issue,
                    project.unwrap_or(agent_work::PROJECT),
                    principal.id()
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        if revoked_by_owner {
            return if outcome.as_deref() == Some("revoked") {
                Ok(())
            } else {
                Err(Error::Conflict("inconsistent claim revocation"))
            };
        }
        if outcome.is_some() || !current {
            return Err(Error::Conflict("claim is no longer current"));
        }
        let next = version
            .checked_add(1)
            .ok_or(Error::Conflict("issue version exhausted"))?;
        tx.execute(
            "UPDATE issues SET version=? WHERE id=?",
            params![next, issue],
        )?;
        revoke_as(&tx, &id, principal.id())?;
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn cancel_active_run(tx: &Transaction<'_>, id: &str, actor: &str) -> Result<()> {
    let claims = tx
        .prepare("SELECT id FROM claims WHERE run_id=? AND outcome IS NULL ORDER BY id")?
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for claim in claims {
        revoke_as(tx, &claim, actor)?;
    }
    // Revokes the agent credential while retaining any admitted execution's stop hold.
    tx.execute("UPDATE runs SET recovery='cancelled' WHERE id=?", [id])?;
    agents::run_event(tx, "agent_cancelled", actor, id)?;
    record_settlement(tx, id, tx.last_insert_rowid())?;
    Ok(())
}

pub(super) fn revoke_as(tx: &Transaction<'_>, claim: &str, actor: &str) -> Result<()> {
    tx.execute(
        "UPDATE claims SET outcome='revoked' WHERE id=? AND outcome IS NULL",
        [claim],
    )?;
    agents::claim_event_as(tx, "claim_revoked", claim, Some(actor))
}

pub(crate) const SETTLED_CURSOR_LEN: usize = opaque_cursor::encoded_len::<8>();

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct SettledAgentPage {
    items: Vec<SettledAgentRun>,
    next_cursor: Option<String>,
}

#[derive(serde::Serialize, ts_rs::TS)]
struct SettledAgentRun {
    run_id: String,
    project_id: String,
    workflow: String,
    state: String,
    runner: String,
    model: String,
    effort: String,
    status: SettledStatus,
    settled_at: i64,
}

#[derive(serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
enum SettledStatus {
    Finished,
    Cancelled,
    Interrupted,
    NotStarted,
}

impl Store {
    pub(crate) fn list_settled_agents(
        &mut self,
        key: &str,
        cursor: Result<Option<String>>,
    ) -> Result<SettledAgentPage> {
        const PAGE: usize = 32;
        const INVALID: Error = Error::Invalid("invalid settled agent cursor");
        let tx = self.db.transaction()?;
        let principal = execution_access::direct_principal(&tx, &self.keys, key)?;
        let binding: (String, Option<String>, Option<String>, Option<String>) = tx.query_row(
            "SELECT c.routing_epoch,b.deployment_id,b.file_id,b.instance_id FROM restore_control c
             LEFT JOIN deployment_instance_binding b ON b.singleton=c.singleton WHERE c.singleton=1",
            [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))
        )?;
        let scope = serde_json::to_vec(&("direct-settled-agents", binding, principal.id()))?;
        let seed = self.keys.shared_runs_cursor_seed();
        let before = match cursor? {
            Some(token) => {
                i64::from_be_bytes(opaque_cursor::open::<8>(&seed, &scope, &token).ok_or(INVALID)?)
            }
            None => i64::MAX,
        };
        // Exactly one immutable event releases a slot: the terminal event for a run
        // that never started, or the verified local stop for an admitted execution.
        // Paging backwards by that event excludes even late stops after page one.
        // Fence the scan *before* filtering to this user's slots. Even when no
        // rows match, a request examines at most 256 activity rows, not the
        // whole history. A primary-key seek finds the next unexamined row.
        const SCAN: i64 = 256;
        let floor = tx.query_row(
            "SELECT sequence FROM activity WHERE sequence<=?1 ORDER BY sequence DESC LIMIT 1 OFFSET ?2",
            params![before, SCAN], |r| r.get::<_, i64>(0),
        ).optional()?;
        let mut stmt = tx.prepare_cached(
            "SELECT a.sequence,r.id,r.agent_project,r.agent_workflow,r.agent_state,r.runner,
                    json_extract(r.launch,'$.model'),json_extract(r.launch,'$.effort'),
                    r.recovery,r.settlement_timestamp
             FROM activity a CROSS JOIN runs r ON r.id=a.run_id
             CROSS JOIN runners t ON t.id=r.runner
             WHERE a.sequence<=?1 AND a.sequence>?4 AND a.kind IN ('run_finished','agent_cancelled','local_stop_verified','local_stop_assumed')
               AND r.issue_id IS NULL AND r.stop_pending=0 AND r.settlement_sequence IS NOT NULL
               AND t.owner=?2
               AND ((r.execution_id IS NULL AND a.sequence=r.settlement_sequence)
                    OR (r.execution_id IS NOT NULL AND a.kind IN ('local_stop_verified','local_stop_assumed')))
             ORDER BY a.sequence DESC LIMIT ?3",
        )?;
        let mut rows = stmt.query(params![
            before,
            principal.id(),
            PAGE + 1,
            floor.unwrap_or(0)
        ])?;
        let mut items = Vec::new();
        let mut next = floor;
        while let Some(r) = rows.next()? {
            if items.len() == PAGE {
                next = Some(r.get(0)?);
                break;
            }
            items.push(SettledAgentRun {
                run_id: r.get(1)?,
                project_id: r.get(2)?,
                workflow: r.get(3)?,
                state: r.get(4)?,
                runner: r.get(5)?,
                model: r.get(6)?,
                effort: r.get(7)?,
                settled_at: r.get(9)?,
                status: match r.get::<_, Option<String>>(8)?.as_deref() {
                    None => SettledStatus::Finished,
                    Some("cancelled" | "cancelled_before_start") => SettledStatus::Cancelled,
                    Some("interrupted") => SettledStatus::Interrupted,
                    Some(_) => SettledStatus::NotStarted,
                },
            });
        }
        let next_cursor = next
            .map(|n| {
                opaque_cursor::seal(&seed, &scope, n.to_be_bytes()).ok_or(Error::InvalidActivity)
            })
            .transpose()?;
        Ok(SettledAgentPage { items, next_cursor })
    }
}

#[cfg(test)]
mod settled_tests {
    use super::*;

    fn insert_run(store: &Store, owner: &str, n: usize) -> anyhow::Result<String> {
        let id = Uuid::from_u128(n as u128).to_string();
        assert_eq!(store.db.execute(
            "INSERT INTO runs(id,agent_launch_request,agent_workflow,agent_state,agent_project,runner,
                        runner_user,seed_id,launch,assignment_deadline,recovery)
             SELECT ?1,?1,h.id,d.initial,p.id,t.id,t.owner,t.seed_id,?3,1000,'cancelled'
             FROM projects p JOIN workflow_heads h ON h.id=p.default_workflow_id
             JOIN workflow_definitions d ON d.revision=h.revision JOIN runners t ON t.owner=?2 WHERE p.id='default'",
            params![id,owner,r#"{"model":"sol","effort":"high"}"#],
        )?,1);
        store.db.execute("INSERT INTO activity(kind,actor,run_id,timestamp) VALUES('agent_cancelled',?1,?2,1000)",params![owner,id])?;
        store.db.execute("UPDATE runs SET settlement_sequence=last_insert_rowid(),settlement_timestamp=1000 WHERE id=?", [&id])?;
        Ok(id)
    }

    #[test]
    fn settled_pagination_is_private_and_stable_as_more_slots_release() -> anyhow::Result<()> {
        let fixture = super::super::recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let member = format!("sk-shu-{}", "ce".repeat(32));
        let proof = hex::encode(execution_access::fingerprint(&member).unwrap());
        store.grant_member("test-user", "colleague".into(), &proof)?;
        store.db.execute("INSERT INTO runners(id,name,owner,seed_id) SELECT 'peer','peer','colleague',seed_id FROM runners WHERE owner='user'",[])?;
        store.db.execute("INSERT INTO runner_credentials(runner,generation,locator,verifier) VALUES('peer',1,zeroblob(32),zeroblob(32))",[])?;
        let oldest = insert_run(&store, "user", 1)?;
        let peer = insert_run(&store, "colleague", 100)?;
        for n in 2..=33 {
            insert_run(&store, "user", n)?;
        }
        let first = store.list_settled_agents("test-user", Ok(None))?;
        assert_eq!(first.items.len(), 32);
        assert_eq!(first.items[0].run_id, Uuid::from_u128(33).to_string());
        assert_eq!(first.items[31].run_id, Uuid::from_u128(2).to_string());
        let cursor = first.next_cursor.unwrap();
        assert!(
            store
                .list_settled_agents(&member, Ok(Some(cursor.clone())))
                .is_err()
        );
        let member_page = store.list_settled_agents(&member, Ok(None))?;
        assert_eq!(member_page.items.len(), 1);
        assert_eq!(member_page.items[0].run_id, peer);
        assert!(member_page.next_cursor.is_none());
        insert_run(&store, "user", 34)?;
        let last = store.list_settled_agents("test-user", Ok(Some(cursor)))?;
        assert_eq!(last.items.len(), 1);
        assert_eq!(last.items[0].run_id, oldest);
        assert!(last.next_cursor.is_none());

        // A sparse page advances past a bounded slice of unrelated activity.
        store.db.execute("WITH RECURSIVE noise(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM noise WHERE n<256)
                      INSERT INTO activity(kind,actor,member_id) SELECT 'member_granted','user','colleague' FROM noise", [])?;
        let sparse = store.list_settled_agents(&member, Ok(None))?;
        assert!(sparse.items.is_empty());
        let final_page =
            store.list_settled_agents(&member, Ok(Some(sparse.next_cursor.unwrap())))?;
        assert_eq!(final_page.items.len(), 1);
        assert_eq!(final_page.items[0].run_id, peer);
        assert!(final_page.next_cursor.is_none());
        Ok(())
    }
}
