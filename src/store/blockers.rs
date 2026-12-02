//! Direct blocking edges, create receipts and the issue projections of a graph edit.
use super::*;

const ADDED: &str = "blocking_relations_added";
const REMOVED: &str = "blocking_relations_removed";

#[derive(serde::Serialize)]
pub(super) struct Blocker {
    issue_id: String,
    pub complete: bool,
}

pub(super) fn direct(db: &Connection, issue: &str) -> Result<Vec<Blocker>> {
    let mut stmt = db.prepare(
        "SELECT prerequisite,complete FROM direct_blockers WHERE dependent=? ORDER BY prerequisite",
    )?;
    Ok(stmt
        .query_map([issue], |r| {
            Ok(Blocker {
                issue_id: r.get(0)?,
                complete: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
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
        "WITH RECURSIVE prerequisites(id) AS (
        SELECT prerequisite FROM issue_blockers WHERE dependent=?1
        UNION
        SELECT b.prerequisite FROM issue_blockers b JOIN prerequisites p ON p.id=b.dependent
    ) SELECT EXISTS(SELECT 1 FROM prerequisites WHERE id=?1)",
        [origin],
        |r| r.get(0),
    )?;
    if cycle {
        return Err(Error::Invalid("blocking relation would create a cycle"));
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

// Only an open prerequisite can invalidate an unstarted reservation. Admission and
// graph changes use the same writer. An admitted execution retains its stop barrier.
fn fence_unstarted(tx: &Transaction<'_>, issue: &str) -> Result<()> {
    let run = tx
        .query_row(
            "UPDATE runs SET recovery='blocked_before_start'
        WHERE issue_id=?1 AND execution_id IS NULL AND finish IS NULL AND recovery IS NULL
        AND EXISTS(SELECT 1 FROM direct_blockers WHERE dependent=?1 AND NOT complete)
        RETURNING id",
            [issue],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    if let Some(run) = run {
        event(tx, "run_blocked_before_start", "user", issue, Some(&run))?;
    }
    Ok(())
}

fn related(tx: &Transaction<'_>, sequence: i64, issue: &str, kind: &str) -> Result<()> {
    tx.execute("UPDATE issues SET version=version+1 WHERE id=?", [issue])?;
    tx.execute(
        "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
        SELECT ?,id,?,workflow_state,version FROM issues WHERE id=?",
        params![sequence, kind, issue],
    )?;
    Ok(())
}

pub(super) fn completed(tx: &Transaction<'_>, sequence: i64, prerequisite: &str) -> Result<()> {
    tx.execute(
        "UPDATE issues SET version=version+1 WHERE id IN
        (SELECT dependent FROM issue_blockers WHERE prerequisite=?)",
        [prerequisite],
    )?;
    tx.execute(
        "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
        SELECT ?,i.id,'blocker_completed',i.workflow_state,i.version FROM issue_blockers b
        JOIN issues i ON i.id=b.dependent WHERE b.prerequisite=?",
        params![sequence, prerequisite],
    )?;
    Ok(())
}

impl Store {
    pub fn create(&mut self, user: &str, request: CreateIssue) -> Result<Created> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        if request.task.trim().is_empty() || request.task.len() > 8192 {
            return Err(Error::Invalid("task must contain 1 to 8192 bytes"));
        }
        let intention = serde_json::to_string(&(&request.blocked_by, &request.blocks))?;
        let tx = self.db.transaction()?;
        let existing = tx
            .query_row(
                "SELECT id,task,initial_links FROM issues WHERE request_id=?",
                [request.request_id.to_string()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, task, links)) = existing {
            if task != request.task || intention != links {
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
        tx.execute(
            "INSERT INTO issues(id,request_id,task,initial_links) VALUES (?,?,?,?)",
            params![
                issue,
                request.request_id.to_string(),
                request.task,
                intention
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
        if !request.blocked_by.is_empty() && !request.blocks.is_empty() {
            validate(&tx, &issue)?;
        }
        event(&tx, "issue_created", "user", &issue, None)?;
        let sequence = tx.last_insert_rowid();
        for peer in request.blocked_by.union(&request.blocks) {
            related(&tx, sequence, &peer.to_string(), ADDED)?;
        }
        for peer in &request.blocks {
            fence_unstarted(&tx, &peer.to_string())?;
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
        let dependent = dependent.to_string();
        let prerequisite = prerequisite.to_string();
        require_issue(&tx, &dependent)?;
        require_issue(&tx, &prerequisite)?;
        let changed = if add {
            insert(&tx, &dependent, &prerequisite)?
        } else {
            tx.execute(
                "DELETE FROM issue_blockers WHERE dependent=? AND prerequisite=?",
                params![dependent, prerequisite],
            )?
        };
        if changed == 0 {
            return Ok(());
        }
        if add {
            validate(&tx, &dependent)?;
        }
        let expired = add && recovery::expire(&tx, (self.clock)())?;
        let kind = if add { ADDED } else { REMOVED };
        tx.execute(
            "UPDATE issues SET version=version+1 WHERE id=?",
            [&dependent],
        )?;
        event(&tx, kind, "user", &dependent, None)?;
        related(&tx, tx.last_insert_rowid(), &prerequisite, kind)?;
        if add {
            fence_unstarted(&tx, &dependent)?;
        }
        tx.commit()?;
        self.dispatch_changed |= expired;
        Ok(())
    }
}
