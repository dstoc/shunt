//! Declared relations, create receipts, and issue projections for graph edits.
use super::*;
use std::collections::BTreeMap;

const ADDED: &str = "blocking_relations_added";
const REMOVED: &str = "blocking_relations_removed";
const DIRECT_DEPENDENT_LIMIT: usize = 32;

#[derive(serde::Serialize, PartialEq, Eq)]
pub(super) struct Blocker {
    pub issue_id: String,
    pub canonical_issue_id: String,
    complete: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    withdrawn: bool,
}

impl Blocker {
    pub fn holds(&self) -> bool {
        !self.complete && !self.withdrawn
    }
}

pub(super) fn direct(db: &Connection, issue: &str) -> Result<Vec<Blocker>> {
    let mut stmt = db.prepare(
        "SELECT prerequisite,canonical,complete,withdrawn FROM direct_blockers WHERE dependent=? ORDER BY prerequisite",
    )?;
    Ok(stmt
        .query_map([issue], |r| {
            Ok(Blocker {
                issue_id: r.get(0)?,
                canonical_issue_id: r.get(1)?,
                complete: r.get(2)?,
                withdrawn: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn direct_dependents(db: &Connection, issue: &str) -> Result<(Vec<String>, bool)> {
    let mut stmt = db.prepare(
        "SELECT dependent FROM issue_blockers INDEXED BY issue_dependents
         WHERE prerequisite=? ORDER BY dependent LIMIT ?",
    )?;
    let mut dependents = stmt
        .query_map(params![issue, DIRECT_DEPENDENT_LIMIT + 1], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let truncated = dependents.len() > DIRECT_DEPENDENT_LIMIT;
    dependents.truncate(DIRECT_DEPENDENT_LIMIT);
    Ok((dependents, truncated))
}

pub(super) fn validate_task(task: &str) -> Result<()> {
    if task.trim().is_empty() || task.len() > 8192 {
        return Err(Error::Invalid("task must contain 1 to 8192 bytes"));
    }
    Ok(())
}

fn require_issue(tx: &Transaction<'_>, issue: &str) -> Result<()> {
    tx.query_row("SELECT 1 FROM issues WHERE id=?", [issue], |_| Ok(()))
        .optional()?
        .ok_or(Error::Missing)
}

// The caller holds the serialized writer. Walk the graph including the staged edits.
// A cycle introduced by a set edit or a new issue's initial links must contain origin.
fn validate(tx: &Transaction<'_>, origin: &str) -> Result<()> {
    let cycle: bool = tx.query_row(
        "WITH RECURSIVE reach(id) AS (
            SELECT prerequisite FROM issue_blockers WHERE dependent=?1 UNION
            SELECT duplicate_of FROM issues WHERE id=?1 AND duplicate_of IS NOT NULL UNION
            SELECT b.prerequisite FROM reach JOIN issue_blockers b ON b.dependent=reach.id UNION
            SELECT i.duplicate_of FROM reach JOIN issues i ON i.id=reach.id WHERE i.duplicate_of IS NOT NULL
        ) SELECT EXISTS(SELECT 1 FROM reach WHERE id=?1)",
        [origin],
        |r| r.get(0),
    )?;
    if cycle {
        return Err(Error::Invalid("relation would create a cycle"));
    }
    // Changing an ancestor can collapse a blocking edge between two other issues.
    let self_link: bool = tx.query_row(
        "WITH RECURSIVE family(id) AS (
            VALUES(?1) UNION ALL SELECT i.id FROM issues i JOIN family ON i.duplicate_of=family.id
        ), neighbors(id) AS (
            SELECT b.prerequisite FROM family JOIN issue_blockers b ON b.dependent=family.id
            UNION ALL SELECT b.dependent FROM family JOIN issue_blockers b ON b.prerequisite=family.id
        ) SELECT EXISTS(SELECT 1 FROM neighbors n JOIN issue_roots r ON r.id=n.id
            WHERE r.canonical=(SELECT canonical FROM issue_roots WHERE id=?1))",
        [origin], |r| r.get(0),
    )?;
    if self_link {
        return Err(Error::Invalid(
            "a blocker resolves to its own canonical issue",
        ));
    }
    Ok(())
}

fn insert(tx: &Transaction<'_>, dependent: &str, prerequisite: &str) -> Result<usize> {
    if dependent == prerequisite {
        return Err(Error::Invalid("an issue cannot block itself"));
    }
    Ok(tx.execute(
        "INSERT INTO issue_blockers VALUES (?,?)
        ON CONFLICT(dependent, prerequisite) DO NOTHING",
        params![dependent, prerequisite],
    )?)
}

// Only unadmitted reservations can lose their claim. Existing executions retain ownership.
fn fence_unstarted(tx: &Transaction<'_>, issue: &str) -> Result<Option<String>> {
    Ok(tx.query_row(
        "UPDATE runs SET recovery=CASE WHEN (SELECT duplicate_of FROM issues WHERE id=?1) IS NULL
            THEN 'blocked_before_start' ELSE 'duplicate_before_start' END
         WHERE issue_id=?1 AND execution_id IS NULL AND finish IS NULL AND recovery IS NULL
         AND ((SELECT duplicate_of FROM issues WHERE id=?1) IS NOT NULL
              OR EXISTS(SELECT 1 FROM direct_blockers WHERE dependent=?1 AND NOT complete AND NOT withdrawn))
         RETURNING id",
        [issue], |r| r.get(0),
    ).optional()?)
}

fn record_blocked_reservation(tx: &Transaction<'_>, issue: &str, actor: &str) -> Result<()> {
    if let Some(run) = fence_unstarted(tx, issue)? {
        event(tx, "run_blocked_before_start", actor, issue, Some(&run))?;
        record_settlement(tx, &run, tx.last_insert_rowid())?;
    }
    Ok(())
}

pub(super) fn related(
    tx: &Transaction<'_>,
    sequence: i64,
    issue: &str,
    kind: &str,
    run: Option<&str>,
) -> Result<()> {
    tx.execute("UPDATE issues SET version=version+1 WHERE id=?", [issue])?;
    tx.execute(
        "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version,run_id)
        SELECT ?,id,?,workflow_state,version,? FROM issues WHERE id=?",
        params![sequence, kind, run, issue],
    )?;
    Ok(())
}

// All declared prerequisites in this subtree resolve through the edited issue.
fn dependents(tx: &Transaction<'_>, issue: &str) -> Result<Vec<String>> {
    let mut stmt = tx.prepare(
        "WITH RECURSIVE family(id) AS (
            VALUES(?) UNION ALL SELECT i.id FROM issues i JOIN family ON i.duplicate_of=family.id
        ) SELECT DISTINCT b.dependent FROM family JOIN issue_blockers b ON b.prerequisite=family.id")?;
    Ok(stmt
        .query_map([issue], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn completed(tx: &Transaction<'_>, sequence: i64, prerequisite: &str) -> Result<()> {
    if canonical(tx, prerequisite)? == prerequisite {
        for id in dependents(tx, prerequisite)? {
            related(tx, sequence, &id, "blocker_completed", None)?;
        }
    }
    Ok(())
}

pub(super) fn reopened(
    tx: &Transaction<'_>,
    sequence: i64,
    before: BTreeMap<String, Vec<Blocker>>,
) -> Result<()> {
    for (dependent, previous) in before {
        let current = direct(tx, &dependent)?;
        if current != previous {
            let mut run = None;
            if current.iter().any(Blocker::holds) && !previous.iter().any(Blocker::holds) {
                run = fence_unstarted(tx, &dependent)?;
            }
            related(tx, sequence, &dependent, "blocker_reopened", run.as_deref())?;
            if let Some(run) = run {
                record_settlement(tx, &run, sequence)?;
            }
        }
    }
    Ok(())
}

pub(super) fn affected_rows(
    tx: &Transaction<'_>,
    issue: &str,
) -> Result<BTreeMap<String, Vec<Blocker>>> {
    dependents(tx, issue)?
        .into_iter()
        .map(|id| {
            let rows = direct(tx, &id)?;
            Ok((id, rows))
        })
        .collect()
}

fn canonical(tx: &Transaction<'_>, issue: &str) -> Result<String> {
    Ok(tx.query_row(
        "SELECT canonical FROM issue_roots WHERE id=?",
        [issue],
        |r| r.get(0),
    )?)
}

struct BlockerAuthor<'a> {
    run: &'a str,
    issue: &'a str,
    claim: Option<&'a str>,
}

fn edit_blocker(
    tx: &Transaction<'_>,
    dependent: &str,
    prerequisite: &str,
    add: bool,
    author: Option<BlockerAuthor<'_>>,
    now: i64,
) -> Result<bool> {
    require_issue(tx, dependent)?;
    require_issue(tx, prerequisite)?;
    let changed = if add {
        insert(tx, dependent, prerequisite)?
    } else {
        tx.execute(
            "DELETE FROM issue_blockers WHERE dependent=? AND prerequisite=?",
            params![dependent, prerequisite],
        )?
    };
    if changed == 0 {
        return Ok(false);
    }
    if add {
        validate(tx, dependent)?;
    }
    // The run-authorized path already sweeps deadlines in with_run.
    let expired = add && author.is_none() && recovery::expire(tx, now)?;
    let kind = if add { ADDED } else { REMOVED };
    let run = author.as_ref().map(|author| author.run);
    tx.execute(
        "UPDATE issues SET version=version+1 WHERE id=?",
        [dependent],
    )?;
    event(tx, kind, run.unwrap_or("user"), dependent, run)?;
    let sequence = tx.last_insert_rowid();
    if let Some(claim) = author.as_ref().and_then(|author| author.claim) {
        tx.execute(
            "UPDATE activity SET claim_id=? WHERE sequence=?",
            params![claim, sequence],
        )?;
    }
    let related_run = author
        .as_ref()
        .filter(|author| author.issue == prerequisite)
        .map(|author| author.run);
    related(tx, sequence, prerequisite, kind, related_run)?;
    if add {
        let actor = if author.is_some() { "server" } else { "user" };
        record_blocked_reservation(tx, dependent, actor)?;
    }
    Ok(expired)
}

impl Store {
    pub fn create(&mut self, user: &str, request: CreateIssue) -> Result<Created> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        validate_task(&request.task)?;
        let intention =
            serde_json::to_string(&(&request.blocked_by, &request.blocks, request.duplicate_of))?;
        let tx = self.db.transaction()?;
        // Resolve the existing revision selector to an identity. Exact create
        // retries compare the identity without rereading the initial state.
        let workflow = match request.workflow_revision {
            Some(revision) => tx
                .query_row(
                    "SELECT workflow_id FROM workflow_definitions WHERE revision=?",
                    [revision],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .ok_or(Error::Invalid("unknown workflow revision"))?,
            None => "default".into(),
        };
        let existing = tx
            .query_row(
                "SELECT id,task,initial_links,workflow_id FROM issues WHERE request_id=?",
                [request.request_id.to_string()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, task, links, original_workflow)) = existing {
            if workflow != original_workflow || task != request.task || intention != links {
                return Err(Error::Conflict(
                    "request ID already used for a different create",
                ));
            }
            return Ok(Created {
                issue_id: parse_id(&id)?,
            });
        }
        let expired = !request.blocks.is_empty() && recovery::expire(&tx, (self.clock)())?;
        let issue_id = Uuid::new_v4();
        let issue = issue_id.to_string();
        let duplicate = request.duplicate_of.map(|id| id.to_string());
        if let Some(target) = &duplicate {
            require_issue(&tx, target)?;
        }
        let initial: String = tx
            .query_row(
                "SELECT d.initial FROM workflow_heads h JOIN workflow_definitions d ON d.revision=h.revision
                 WHERE h.id=? AND (?2 IS NULL OR h.revision=?2)",
                params![workflow, request.workflow_revision],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error::Invalid("unknown current workflow revision"))?;
        tx.execute(
            "INSERT INTO issues(id,request_id,task,initial_links,duplicate_of,workflow_id,workflow_state) VALUES (?,?,?,?,?,?,?)",
            params![
                issue,
                request.request_id.to_string(),
                request.task,
                intention,
                duplicate, workflow, initial
            ],
        )?;
        for prerequisite in &request.blocked_by {
            let peer = prerequisite.to_string();
            require_issue(&tx, &peer)?;
            insert(&tx, &issue, &peer)?;
        }
        for dependent in &request.blocks {
            let peer = dependent.to_string();
            require_issue(&tx, &peer)?;
            insert(&tx, &peer, &issue)?;
        }
        if !request.blocked_by.is_empty() || !request.blocks.is_empty() {
            validate(&tx, &issue)?;
        }
        event(&tx, "issue_created", "user", &issue, None)?;
        let sequence = tx.last_insert_rowid();
        for peer_id in request.blocked_by.union(&request.blocks) {
            let peer = peer_id.to_string();
            let run = if duplicate.is_some() && request.blocks.contains(peer_id) {
                fence_unstarted(&tx, &peer)?
            } else {
                None
            };
            related(&tx, sequence, &peer, ADDED, run.as_deref())?;
            if let Some(run) = run {
                record_settlement(&tx, &run, sequence)?;
            }
        }
        if let Some(target) = duplicate {
            related(&tx, sequence, &target, "duplicate_changed", None)?;
        } else {
            for peer in request.blocks {
                record_blocked_reservation(&tx, &peer.to_string(), "user")?;
            }
        }
        tx.commit()?;
        self.dispatch_changed |= expired;
        Ok(Created { issue_id })
    }

    pub fn set_blocker(
        &mut self,
        user: &str,
        dependent: Uuid,
        prerequisite: Uuid,
        add: bool,
    ) -> Result<()> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let tx = self.db.transaction()?;
        let expired = edit_blocker(
            &tx,
            &dependent.to_string(),
            &prerequisite.to_string(),
            add,
            None,
            (self.clock)(),
        )?;
        tx.commit()?;
        self.dispatch_changed |= expired;
        Ok(())
    }

    pub fn set_run_blocker(
        &mut self,
        id: Uuid,
        key: &str,
        execution: Uuid,
        dependent: Uuid,
        prerequisite: Uuid,
        add: bool,
    ) -> Result<()> {
        self.with_run(id, key, RunAccess::Report(execution), |tx, run, now| {
            run.running()?;
            restore::allow_work(tx)?;
            run.current_entry(tx)?;
            let dependent = dependent.to_string();
            let prerequisite = prerequisite.to_string();
            if dependent != run.issue && prerequisite != run.issue {
                let created: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM proposals WHERE creator_run=? AND child IN (?,?))",
                    params![run.id, dependent, prerequisite],
                    |r| r.get(0),
                )?;
                if !created {
                    return Err(Error::Unauthorized);
                }
            }
            edit_blocker(
                tx,
                &dependent,
                &prerequisite,
                add,
                Some(BlockerAuthor {
                    run: &run.id,
                    issue: &run.issue,
                    claim: None,
                }),
                now,
            )?;
            Ok(())
        })
    }

    pub(crate) fn set_claim_blocker(
        &mut self,
        authority: (Uuid, Uuid, Uuid),
        key: &str,
        endpoints: (Uuid, Uuid),
        add: bool,
    ) -> Result<()> {
        let (run, execution, claim) = authority;
        let (dependent, prerequisite) = endpoints;
        let dependent = dependent.to_string();
        let prerequisite = prerequisite.to_string();
        let claim = claim.to_string();
        let now = (self.clock)();
        self.agent_transaction(run, key, execution, |tx, run| {
            let issue: String = tx
                .query_row(
                    "SELECT c.issue_id FROM claims c JOIN issues i ON i.id=c.issue_id
                 WHERE c.id=?1 AND c.run_id=?2 AND c.outcome IS NULL
                 AND c.state_entry=i.state_entry_version AND c.issue_id IN (?3,?4)",
                    params![claim, run, dependent, prerequisite],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(Error::Unauthorized)?;
            restore::allow_work(tx)?;
            edit_blocker(
                tx,
                &dependent,
                &prerequisite,
                add,
                Some(BlockerAuthor {
                    run,
                    issue: &issue,
                    claim: Some(&claim),
                }),
                now,
            )?;
            Ok(())
        })
    }

    pub fn change_duplicate(&mut self, user: &str, id: Uuid, edit: ChangeDuplicate) -> Result<()> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let (expected, target) = match edit {
            ChangeDuplicate::Add { target } => (None, Some(target)),
            ChangeDuplicate::Move { from, to } => (Some(from), Some(to)),
            ChangeDuplicate::Remove { target } => (Some(target), None),
        };
        let tx = self.db.transaction()?;
        let alias = id.to_string();
        let current: Option<String> = tx
            .query_row(
                "SELECT duplicate_of FROM issues WHERE id=?",
                [&alias],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        let expected = expected.map(|id| id.to_string());
        let target = target.map(|id| id.to_string());
        for peer in expected.iter().chain(target.iter()) {
            require_issue(&tx, peer)?;
        }
        if current == target || (target.is_none() && current != expected) {
            return Ok(());
        }
        if current != expected {
            return Err(Error::Conflict(
                "duplicate target changed; inspect the issue",
            ));
        }
        if target.as_ref() == Some(&alias) {
            return Err(Error::Invalid("an issue cannot duplicate itself"));
        }
        let expired = recovery::expire(&tx, (self.clock)())?;
        let before = affected_rows(&tx, &alias)?;
        tx.execute(
            "UPDATE issues SET duplicate_of=?,version=version+1 WHERE id=?",
            params![target, alias],
        )?;
        if target.is_some() {
            validate(&tx, &alias)?;
        }
        let mut changes = BTreeMap::new();
        for (dependent, rows) in before {
            if direct(&tx, &dependent)? != rows {
                changes.insert(dependent, "blocker_resolution_changed");
            }
        }
        for peer in current.into_iter().chain(target) {
            changes.insert(peer, "duplicate_changed");
        }
        let run = fence_unstarted(&tx, &alias)?;
        event(&tx, "duplicate_changed", "user", &alias, run.as_deref())?;
        let sequence = tx.last_insert_rowid();
        if let Some(run) = run {
            record_settlement(&tx, &run, sequence)?;
        }
        for (peer, kind) in changes {
            let run = fence_unstarted(&tx, &peer)?;
            related(&tx, sequence, &peer, kind, run.as_deref())?;
            if let Some(run) = run {
                record_settlement(&tx, &run, sequence)?;
            }
        }
        tx.commit()?;
        self.dispatch_changed |= expired;
        Ok(())
    }
}
