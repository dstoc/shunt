//! Manual parking withdraws an issue from both queues without adding strikes.
use super::*;

impl Store {
    pub(crate) fn park_issue<'a>(
        &mut self,
        owner: &str,
        project: Option<&str>,
        id: impl Into<issues::OwnerIssueOperand<'a>>,
        base_version: Result<i64>,
    ) -> Result<()> {
        let selected = project;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let editor = project_graph::Editor::authorize(
            &tx,
            &self.keys,
            owner,
            crate::integration_grant::Capability::ParkIssue,
        )?;
        let project = editor.require_project(&tx, selected)?;
        let base_version = base_version?;
        if base_version < 1 {
            return Err(Error::Invalid("expected a positive issue version"));
        }
        let issue = id
            .into()
            .resolve(&tx, selected)
            .map_err(|e| editor.conceal_missing(e))?;
        let (version, before, category): (i64, bool, Option<String>) = tx
            .query_row(
                "SELECT i.version,i.manually_parked,s.kind FROM issues i
                 LEFT JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
                 WHERE i.id=? AND i.project_id=?",
                params![issue, project],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or_else(|| editor.conceal_missing(Error::Missing))?;
        project_archive::allow_write(&tx, project)?;
        if version != base_version {
            return Err(Error::Conflict("stale issue version"));
        }
        if !matches!(category.as_deref(), Some("backlog" | "active")) {
            return Err(Error::Conflict(
                "parking requires an established nonterminal issue",
            ));
        }
        if before {
            return Ok(());
        }
        let next = version
            .checked_add(1)
            .ok_or(Error::Conflict("issue version exhausted"))?;
        // Let the version trigger withdraw an existing route and emit its
        // queue exit in this transaction, before recording the manual park.
        tx.execute(
            "UPDATE issues SET manually_parked=1,version=? WHERE id=?",
            params![next, issue],
        )?;
        event(&tx, "issue_manually_parked", editor.actor(), &issue, None)?;
        let sequence = tx.last_insert_rowid();
        let claim = tx
            .query_row(
                "SELECT id FROM claims WHERE issue_id=? AND outcome IS NULL",
                [&issue],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        if let Some(claim) = &claim {
            agent_controls::revoke_as(&tx, claim, editor.actor())?;
        }
        editor.record(
            &tx,
            sequence,
            project_graph::Operands::Park(claim.as_deref()),
        )?;
        tx.commit()?;
        Ok(())
    }
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let invalid: bool = db.query_row(
        "WITH history AS (
           SELECT a.*,lag(a.issue_version,1,1) OVER events AS previous_version,
             lag(a.kind,1,'issue_manual_park_cleared') OVER events AS previous_kind
           FROM activity a WHERE a.kind IN ('issue_manually_parked','issue_manual_park_cleared')
           WINDOW events AS (PARTITION BY a.issue_id ORDER BY a.sequence)
         )
         SELECT EXISTS (
           SELECT 1 FROM history h LEFT JOIN issues i ON i.id=h.issue_id
           LEFT JOIN workflow_definitions d ON d.revision=h.definition_revision
           LEFT JOIN workflow_states s ON (s.revision,s.id)=(h.definition_revision,h.workflow_state)
           WHERE i.id IS NULL OR h.valid_subject IS NOT 1 OR h.issue_version>i.version
              OR d.workflow_id IS NOT coalesce((
                SELECT source.workflow_id FROM direct_move_audit move
                JOIN workflow_definitions source ON source.revision=move.source_revision
                WHERE move.issue_id=h.issue_id AND move.sequence>h.sequence
                ORDER BY move.sequence LIMIT 1),i.workflow_id)
              OR h.previous_version IS NULL OR h.issue_version<=h.previous_version
              OR h.kind=h.previous_kind OR (s.kind IN ('backlog','active')) IS NOT TRUE
         ) OR EXISTS (
           SELECT 1 FROM issues i WHERE i.manually_parked IS NOT coalesce((
             SELECT kind='issue_manually_parked' FROM activity
             WHERE issue_id=i.id AND kind IN ('issue_manually_parked','issue_manual_park_cleared')
             ORDER BY sequence DESC LIMIT 1
           ),0)
         ) OR EXISTS (
           SELECT 1 FROM claims c INDEXED BY one_live_claim
           CROSS JOIN issues i ON i.id=c.issue_id
           WHERE c.outcome IS NULL AND i.manually_parked=1
         ) OR EXISTS (
           SELECT 1 FROM agent_routes r JOIN issues i ON i.id=r.issue_id
           WHERE i.manually_parked=1
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(!invalid, "inconsistent manual issue parking or live claim");
    // Skip aggregating claim events if no consent has ever been denied.
    let has_denials: bool = db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM activity
           WHERE kind IN ('issue_manually_parked','issue_manual_park_cleared')
             AND kind='issue_manually_parked'
         )",
        [],
        |r| r.get(0),
    )?;
    if !has_denials {
        return Ok(());
    }
    // Seek the consent as of claim creation and the first later denial.
    // If a claim reaches that denial live, the owner must have revoked it
    // in the same issue version and with the immediately following event.
    let invalid_history: bool = db.query_row(
        &format!(
            "WITH lifetimes AS MATERIALIZED ({})
             SELECT EXISTS (
               SELECT 1 FROM claims c LEFT JOIN lifetimes l ON l.claim_id=c.id
               LEFT JOIN activity ended ON ended.sequence=l.closed
               LEFT JOIN activity denial ON denial.sequence=(
                 SELECT a.sequence FROM activity a WHERE a.issue_id=c.issue_id
                   AND a.kind IN ('issue_manually_parked','issue_manual_park_cleared')
                   AND a.kind='issue_manually_parked' AND a.sequence>l.opened
                 ORDER BY a.sequence LIMIT 1
               )
               WHERE EXISTS (
                 SELECT 1 FROM activity a WHERE a.issue_id=c.issue_id
                   AND a.kind IN ('issue_manually_parked','issue_manual_park_cleared')
                   AND a.kind='issue_manually_parked'
               ) AND (
                 l.starts IS NOT 1 OR l.opened IS NULL
                 OR CASE WHEN c.outcome IS NULL THEN l.ends IS NOT 0
                         ELSE l.ends IS NOT 1 OR l.closed IS NULL OR l.closed<=l.opened END
                 OR coalesce((
                   SELECT a.kind='issue_manually_parked' FROM activity a
                   WHERE a.issue_id=c.issue_id AND a.sequence<l.opened
                     AND a.kind IN ('issue_manually_parked','issue_manual_park_cleared')
                   ORDER BY a.sequence DESC LIMIT 1
                 ),0)
                 OR (denial.sequence IS NOT NULL AND (
                   l.closed<denial.sequence OR
                   (l.closed=denial.sequence+1 AND ended.kind='claim_revoked'
                    AND ended.actor=denial.actor AND ended.issue_version=denial.issue_version)
                 ) IS NOT TRUE)
               )
             )",
            agents::CLAIM_LIFETIMES
        ),
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(
        !invalid_history,
        "claim history violates manual issue parking"
    );
    Ok(())
}
