use crate::store::agents::CLAIM_LIFETIMES;
use anyhow::{Result, ensure};
use rusqlite::Connection;

/// Verify persisted run and claim evidence. Callers enforce the supported
/// project scope before accepting a database.
pub(crate) fn verify_persisted_runs(db: &Connection) -> Result<()> {
    verify_settlements(db)?;
    verify_claims(db)?;
    verify_sibling_lifecycle(db)
}

fn verify_settlements(db: &Connection) -> Result<()> {
    // Recognize the terminal projections from usage-settlement-schema.sql at
    // the stored sequence. Both activity joins use their primary keys.
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM runs r
            LEFT JOIN activity a ON a.sequence=r.settlement_sequence
            LEFT JOIN activity_related p ON p.issue_id=r.issue_id AND p.sequence=a.sequence
            WHERE (r.finish IS NOT NULL OR r.recovery IS NOT NULL)
              AND (a.sequence IS NULL OR r.settlement_timestamp IS NOT a.timestamp OR (
                (a.run_id=r.id AND a.issue_id IS r.issue_id AND (
                    (a.kind='run_finished' AND (r.finish IS NOT NULL OR r.recovery IN ('launch_timeout','interrupted')))
                    OR (a.kind='agent_cancelled' AND a.actor IN
                        ('user',(SELECT owner FROM runners WHERE id=r.runner))
                        AND r.recovery='cancelled' AND r.issue_id IS NULL)
                    OR (a.kind='run_cancelled_before_start' AND r.recovery='cancelled_before_start')
                    OR (a.kind IN ('run_blocked_before_start','duplicate_changed')
                        AND r.recovery IN ('blocked_before_start','duplicate_before_start'))
                ))
                OR (p.run_id=r.id AND (
                    ((EXISTS(SELECT 1 FROM instance_users u WHERE u.id=a.actor AND
                        (u.id='user' OR (u.grant_sequence<a.sequence
                        AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence))))
                      OR (a.kind='issue_created' AND EXISTS (
                        SELECT 1 FROM external_issue_create_audit audit
                        WHERE audit.sequence=a.sequence AND audit.issue_id=a.issue_id))
                      OR (a.kind='duplicate_changed' AND EXISTS (
                        SELECT 1 FROM external_issue_graph_audit audit
                        WHERE audit.sequence=a.sequence AND audit.blocker_issue IS NULL
                          AND (audit.old_target IS NOT NULL OR audit.new_target IS NOT NULL))))
                     AND r.recovery IN ('blocked_before_start','duplicate_before_start')
                     AND ((a.kind='duplicate_changed' AND p.kind IN ('duplicate_changed','blocker_resolution_changed'))
                          OR (a.kind='issue_created' AND p.kind='blocking_relations_added')))
                    OR (p.kind='blocker_reopened' AND r.recovery='blocked_before_start'
                        AND a.run_id IS NULL AND a.claim_id IS NULL AND a.issue_id<>p.issue_id AND (
                          (a.kind='issue_transitioned' AND EXISTS (
                              SELECT 1 FROM instance_users u WHERE u.id=a.actor AND
                              (u.id='user' OR (u.grant_sequence<a.sequence
                              AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence))))
                            AND EXISTS (
                              SELECT 1 FROM workflow_edges e
                              JOIN workflow_states source ON (source.revision,source.id)=(e.revision,e.source)
                              JOIN workflow_states target ON (target.revision,target.id)=(e.revision,e.destination)
                              WHERE (e.revision,e.source,e.action,e.destination)=
                                    (a.workflow_revision,a.from_state,a.action,a.workflow_state)
                                AND source.kind='terminal' AND target.kind='active' AND e.user_action))
                          OR (a.kind='issue_directly_moved' AND EXISTS (
                              SELECT 1 FROM direct_move_audit move
                              JOIN workflow_states source ON (source.revision,source.id)=(move.source_revision,a.from_state)
                              JOIN workflow_states target ON (target.revision,target.id)=(a.workflow_revision,a.workflow_state)
                              WHERE (move.sequence,move.issue_id)=(a.sequence,a.issue_id)
                                AND source.kind='terminal' AND target.kind IN ('active','backlog')))
                        ))
                ))
              ) IS NOT TRUE)
        )",
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent run settlement activity");
    let mut scoped = db.prepare(
        "SELECT launch,finish,receipt FROM runs
         WHERE issue_id IS NULL AND finish IS NOT NULL",
    )?;
    let mut rows = scoped.query([])?;
    while let Some(row) = rows.next()? {
        let launch: crate::store::agents::AgentLaunch =
            serde_json::from_str(&row.get::<_, String>(0)?)?;
        let finish: shunt::protocol::Finish = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let receipt: shunt::protocol::Receipt = serde_json::from_str(&row.get::<_, String>(2)?)?;
        launch.check_reported_checkout(&finish.process)?;
        launch.check_reported_checkout(&receipt.process)?;
    }
    Ok(())
}

pub(super) fn verify_claims(db: &Connection) -> Result<()> {
    verify_agent_launch_scopes(db)?;
    // Project does not change. Closed claims and proposals retain the
    // workflow recorded at their creation rather than the issue's new one.
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS (
            SELECT 1 FROM claims c LEFT JOIN runs r ON r.id=c.run_id
            JOIN issues i ON i.id=c.issue_id
            WHERE r.id IS NULL OR r.issue_id IS NOT NULL OR r.execution_id IS NULL
               OR r.agent_project IS NOT i.project_id
               OR EXISTS (
                   SELECT 1 FROM activity opened LEFT JOIN workflow_definitions d
                     ON d.revision=opened.definition_revision
                   WHERE opened.kind='issue_claimed' AND opened.claim_id=c.id
                     AND d.workflow_id IS NOT r.agent_workflow)
               OR (r.agent_workflow IS NOT i.workflow_id AND (
                   c.outcome IS NULL OR NOT EXISTS (
                       SELECT 1 FROM activity opened JOIN workflow_definitions d
                         ON d.revision=opened.definition_revision
                       WHERE opened.kind='issue_claimed' AND opened.claim_id=c.id
                         AND opened.run_id=r.id AND opened.actor=r.id
                         AND opened.issue_id=i.id AND opened.issue_version=c.observed_version
                         AND d.workflow_id=r.agent_workflow)))
               OR (c.outcome IS NULL AND (r.finish IS NOT NULL OR r.recovery IS NOT NULL))
        ) AND NOT EXISTS (
            SELECT 1 FROM activity a LEFT JOIN claims c ON c.id=a.claim_id
            WHERE (a.kind IN ('issue_claimed','claim_revoked','claim_expired','claim_stalled',
                              'claim_handoff_confirmed') AND a.claim_id IS NULL)
               OR (a.kind IN ('duplicate_changed','parent_changed') AND NOT EXISTS(SELECT 1 FROM instance_users u WHERE u.id=a.actor AND
                        (u.id='user' OR (u.grant_sequence<a.sequence
                        AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence))))
                        AND NOT EXISTS(SELECT 1 FROM external_issue_graph_audit g
                            WHERE g.sequence=a.sequence AND g.blocker_issue IS NULL
                              AND (g.old_target IS NOT NULL OR g.new_target IS NOT NULL))
                        AND a.claim_id IS NULL)
               OR (a.claim_id IS NOT NULL AND (
                      c.id IS NULL OR a.run_id IS NOT c.run_id
                      OR (a.issue_id IS NOT c.issue_id AND a.kind NOT IN
                          ('blocking_relations_added','blocking_relations_removed','duplicate_changed','parent_changed'))
                      OR (a.kind IN ('duplicate_changed','parent_changed') AND (
                          a.actor IS NOT c.run_id
                          OR (a.issue_id IS NOT c.issue_id AND NOT EXISTS (
                              SELECT 1 FROM activity_related ar
                              JOIN issues alias ON alias.id=a.issue_id
                              JOIN issues target ON target.id=ar.issue_id
                              WHERE ar.sequence=a.sequence AND ar.issue_id=c.issue_id
                                AND ar.kind=a.kind AND ar.run_id=c.run_id
                                AND alias.project_id=target.project_id))))
                      OR (a.kind='claim_revoked' AND (c.outcome IS NOT 'revoked'
                          OR (a.actor IS NOT c.run_id AND NOT EXISTS(
                              SELECT 1 FROM instance_users u WHERE u.id=a.actor
                              AND (u.id='user' OR (u.grant_sequence<a.sequence
                                   AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence))))
                              AND NOT EXISTS(
                                SELECT 1 FROM direct_move_audit m JOIN activity move USING(sequence)
                                WHERE m.revoked_claim=c.id AND m.issue_id=a.issue_id
                                  AND move.sequence+1=a.sequence AND move.actor=a.actor
                                  AND move.issue_version=a.issue_version)
                              AND NOT EXISTS(
                                SELECT 1 FROM external_issue_graph_audit g JOIN activity parked USING(sequence)
                                WHERE g.revoked_claim=c.id AND parked.issue_id=a.issue_id
                                  AND parked.kind='issue_manually_parked' AND parked.sequence+1=a.sequence
                                  AND parked.actor=a.actor AND parked.issue_version=a.issue_version))))
                      OR (a.kind='claim_expired' AND c.outcome IS NOT 'expired')
                      OR (a.kind='claim_stalled' AND c.outcome IS NOT 'stalled')
                      OR (a.kind='claim_handoff_confirmed' AND (
                          a.actor IS NOT c.run_id OR c.outcome IS NOT 'handed_off' OR NOT EXISTS (
                              SELECT 1 FROM claim_handoffs h
                              WHERE h.claim_id=c.id AND h.base_version+1=a.issue_version)))))
        ) AND NOT EXISTS (
            SELECT 1 FROM claims c LEFT JOIN claim_handoffs h ON h.claim_id=c.id
            LEFT JOIN (
                SELECT claim_id,count(*) AS n FROM activity
                WHERE kind='claim_handoff_confirmed' GROUP BY claim_id
            ) a ON a.claim_id=c.id
            WHERE (c.outcome IS 'handed_off') IS NOT (h.claim_id IS NOT NULL)
               OR (h.claim_id IS NOT NULL AND a.n IS NOT 1)
        ) AND NOT EXISTS (
            SELECT 1 FROM activity a
            LEFT JOIN runs r ON r.id=a.run_id
            WHERE a.kind='issue_proposed' AND (
                a.claim_id IS NOT NULL OR a.issue_version IS NOT 1 OR a.workflow_state IS NOT NULL
                OR a.actor IS NOT a.run_id OR NOT EXISTS (
                    SELECT 1 FROM proposals p WHERE p.child=a.issue_id AND p.creator_run=a.run_id)
                OR NOT EXISTS (
                    SELECT 1 FROM activity started
                    WHERE started.run_id=a.run_id AND started.kind='agent_started'
                      AND started.actor=a.run_id AND started.issue_id IS NULL
                      AND started.claim_id IS NULL AND started.sequence<a.sequence)
                OR (r.settlement_sequence IS NOT NULL AND a.sequence>=r.settlement_sequence))
        ) AND NOT EXISTS (
            SELECT 1 FROM proposals p
            JOIN issues child ON child.id=p.child
            LEFT JOIN runs r ON r.id=p.creator_run
            WHERE r.id IS NULL OR r.issue_id IS NOT NULL OR r.execution_id IS NULL
               OR r.agent_workflow IS NOT (
                   SELECT d.workflow_id FROM activity origin JOIN workflow_definitions d
                     ON d.revision=origin.definition_revision
                   WHERE origin.kind='issue_proposed' AND origin.issue_id=p.child)
               OR child.project_id IS NOT r.agent_project
               OR (SELECT count(*) FROM activity a
                   WHERE a.kind='issue_proposed' AND a.issue_id=p.child)<>1
               OR json_array_length(p.initial_links)<>2
               OR json_type(p.initial_links,'$[0]') IS NOT 'array'
               OR json_type(p.initial_links,'$[1]') IS NOT 'array'
               OR EXISTS (
                    SELECT 1 FROM json_each(p.initial_links) direction
                    JOIN json_each(direction.value) peer
                    GROUP BY peer.value HAVING count(*)>1)
               OR EXISTS (
                    SELECT 1 FROM json_each(p.initial_links) direction
                    JOIN json_each(direction.value) peer
                    LEFT JOIN issues i ON i.id=peer.value
                    WHERE peer.type<>'text' OR peer.value=p.child
                       OR i.project_id IS NOT child.project_id
                       OR NOT EXISTS (
                            SELECT 1 FROM activity origin
                            JOIN activity_related ar ON ar.sequence=origin.sequence
                            WHERE origin.issue_id=p.child AND origin.kind='issue_proposed'
                              AND ar.issue_id=peer.value AND ar.kind='blocking_relations_added'
                              AND ar.run_id IS NULL
                              AND ar.issue_version BETWEEN 2 AND i.version))
               OR EXISTS (
                    SELECT 1 FROM activity origin JOIN activity_related ar ON ar.sequence=origin.sequence
                    WHERE origin.issue_id=p.child AND origin.kind='issue_proposed'
                      AND NOT (ar.kind='parent_changed' AND EXISTS(SELECT 1 FROM issue_parent_history h WHERE h.sequence=origin.sequence AND h.new_parent=ar.issue_id))
                      AND NOT (ar.kind='blocker_resolution_changed' AND EXISTS(SELECT 1 FROM issues d WHERE d.id=ar.issue_id AND d.project_id=child.project_id))
                      AND (ar.kind<>'blocking_relations_added' OR NOT EXISTS (
                          SELECT 1 FROM json_each(p.initial_links) direction
                          JOIN json_each(direction.value) peer WHERE peer.value=ar.issue_id)))
        )",
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent claim activity");
    verify_duplicate_claims(db)?;
    crate::store::agents::verify_handoff_selectors(db)?;
    verify_handoff_blockers(db)
}

const TYPED_AGENT_STARTS: &str = "
    SELECT run_id,min(sequence) AS sequence,min(timestamp) AS timestamp
    FROM activity WHERE kind='agent_started' AND run_id IS NOT NULL
    GROUP BY run_id HAVING count(*)=1
      AND count(*) FILTER (WHERE actor=run_id AND issue_id IS NULL AND claim_id IS NULL)=1";

pub(super) fn verify_artifact_publications(db: &Connection) -> Result<()> {
    // The revision history verifier checks publication order within each workflow.
    // The recorded revision and its successor bound the effective interval.
    // The credential-history and audience verifiers check the event-time key,
    // grant lifetime, project membership, and route boundary. Require this
    // exact grant's audience and, for folders, the attachment capability.
    let consistent: bool = db.query_row(
        &format!(
            "WITH lifetimes AS MATERIALIZED ({CLAIM_LIFETIMES}), starts AS ({TYPED_AGENT_STARTS}),
             uploads AS MATERIALIZED (
                 SELECT id,issue,base_version,state_entry_version,publication_sequence,0 AS folder
                 FROM artifact_versions WHERE request_id IS NOT NULL
                 UNION ALL
                 SELECT id,issue,base_version,state_entry_version,publication_sequence,1
                 FROM artifact_folders WHERE request_id IS NOT NULL
             )
             SELECT NOT EXISTS (
                 SELECT 1 FROM uploads v
                 JOIN issues i ON i.id=v.issue
                 LEFT JOIN activity a ON a.sequence=v.publication_sequence
                 LEFT JOIN claims c ON c.id=a.claim_id
                 LEFT JOIN runs r ON r.id=a.run_id
                 LEFT JOIN lifetimes l ON l.claim_id=c.id
                 LEFT JOIN starts s ON s.run_id=r.id
                 LEFT JOIN workflow_definitions published ON published.revision=a.definition_revision
                 LEFT JOIN workflow_states state ON (state.revision,state.id)=(published.revision,a.workflow_state)
                 LEFT JOIN activity publication ON publication.definition_revision=published.revision
                      AND publication.kind='workflow_definition_published'
                 WHERE (
                     a.kind IS NOT 'artifact_published' OR a.issue_id IS NOT v.issue
                     OR a.issue_version IS NOT v.base_version+1 OR a.issue_version>i.version
                     OR a.action IS NOT NULL OR a.from_state IS NOT NULL
                     OR a.from_entry_version IS NOT NULL OR a.workflow_revision IS NOT NULL
                     OR EXISTS (SELECT 1 FROM activity_related related WHERE related.sequence=a.sequence)
                     OR CASE
                     WHEN a.external_credential_id IS NOT NULL THEN (
                         a.run_id IS NULL AND a.claim_id IS NULL AND a.route_project_id IS i.project_id
                         AND EXISTS (
                             SELECT 1 FROM integration_key_history h
                             JOIN integration_key k ON k.id=h.integration_id
                             JOIN external_project_grants g ON g.integration_id=k.id AND g.grant_id=a.route_grant_id
                             JOIN actor_route_activity audience
                               ON (audience.sequence,audience.issue_id,audience.grant_id,audience.project_id)
                                = (a.sequence,v.issue,g.grant_id,i.project_id)
                             WHERE h.credential_id=a.external_credential_id AND k.actor=a.route_actor
                               AND a.actor=('external:'||k.actor) AND (v.folder=0 OR g.attach_artifacts=1) AND audience.related=0
                         )
                         AND state.kind='active' AND publication.sequence<a.sequence
                         AND NOT EXISTS (
                             SELECT 1 FROM activity successor
                             WHERE successor.kind='workflow_definition_published'
                               AND successor.definition_revision=(
                                   SELECT next.revision FROM workflow_definitions next
                                   WHERE next.workflow_id=published.workflow_id AND next.revision>published.revision
                                   ORDER BY next.revision LIMIT 1
                               )
                               AND successor.sequence<=a.sequence
                         )
                         AND v.state_entry_version=(
                             SELECT CASE WHEN visit.sequence<a.sequence AND visit.workflow_state IS a.workflow_state
                                          AND graph.workflow_id=published.workflow_id THEN visit.issue_version END
                             FROM activity visit
                             JOIN workflow_definitions graph ON graph.revision=visit.definition_revision
                             WHERE visit.issue_id=v.issue AND visit.issue_version<=v.base_version
                               AND visit.kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
                             ORDER BY visit.issue_version DESC LIMIT 1
                         )
                         AND coalesce((
                             SELECT visit.sequence>a.sequence FROM activity visit
                             WHERE visit.issue_id=v.issue AND visit.issue_version>v.base_version
                               AND visit.kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
                             ORDER BY visit.issue_version LIMIT 1
                         ), true)
                     ) IS NOT TRUE
                     WHEN a.route_actor IS NOT NULL OR a.route_project_id IS NOT NULL OR a.route_grant_id IS NOT NULL
                       THEN TRUE
                     WHEN a.run_id IS NULL THEN
                         NOT EXISTS(SELECT 1 FROM instance_users u WHERE u.id=a.actor AND
                        (u.id='user' OR (u.grant_sequence<a.sequence
                        AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence)))) OR a.claim_id IS NOT NULL
                     ELSE (
                         v.folder=0 AND a.actor IS r.id AND c.run_id IS r.id AND c.issue_id IS v.issue
                         AND r.issue_id IS NULL AND r.execution_id IS NOT NULL
                         AND r.agent_project IS i.project_id
                         AND published.workflow_id IS r.agent_workflow AND a.workflow_state IS r.agent_state
                         AND state.kind='active' AND publication.sequence<a.sequence
                         AND NOT EXISTS (
                             SELECT 1 FROM activity successor
                             WHERE successor.kind='workflow_definition_published'
                               AND successor.definition_revision=(
                                   SELECT next.revision FROM workflow_definitions next
                                   WHERE next.workflow_id=published.workflow_id AND next.revision>published.revision
                                   ORDER BY next.revision LIMIT 1
                               )
                               AND successor.sequence<=a.sequence
                         )
                         AND c.observed_version<=v.base_version AND c.state_entry=v.state_entry_version
                         AND l.starts=1 AND l.opened<a.sequence
                         AND s.sequence>r.agent_activity_cutoff AND s.sequence<l.opened
                         AND (r.settlement_sequence IS NULL OR a.sequence<r.settlement_sequence)
                         AND ((c.outcome IS NULL AND l.ends=0) OR (l.ends=1 AND l.closed>a.sequence))
                         AND v.state_entry_version=(
                             SELECT CASE WHEN visit.sequence<a.sequence
                                          AND visit.workflow_state IS a.workflow_state
                                         THEN visit.issue_version END
                             FROM activity visit WHERE visit.issue_id=v.issue
                              AND visit.issue_version<=v.base_version
                              AND visit.kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
                             ORDER BY visit.issue_version DESC LIMIT 1
                         )
                         AND coalesce((
                             SELECT visit.sequence>a.sequence FROM activity visit
                             WHERE visit.issue_id=v.issue AND visit.issue_version>v.base_version
                               AND visit.kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
                             ORDER BY visit.issue_version LIMIT 1
                         ), true)
                     ) IS NOT TRUE END
                 )
             ) AND NOT EXISTS (
                 SELECT 1 FROM activity a LEFT JOIN uploads v ON v.publication_sequence=a.sequence
                 WHERE a.kind='artifact_published' AND v.id IS NULL
             ) AND NOT EXISTS (
                 SELECT 1 FROM uploads GROUP BY publication_sequence HAVING count(*)<>1
             )"
        ),
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent artifact publication activity");
    Ok(())
}

fn verify_duplicate_claims(db: &Connection) -> Result<()> {
    // The edit records one representative claim. When it belongs to a
    // direct target, every recorded direct target needed a live claim.
    // Peer projections identify those targets; they cannot prove completeness.
    // Group lifecycle rows once, then seek each endpoint's neighboring state
    // entries using the existing issue/version index.
    let consistent: bool = db.query_row(
        &format!("WITH edits AS MATERIALIZED (
             SELECT a.sequence,a.run_id,a.issue_id,a.issue_version,c.id AS claim_id,c.issue_id AS witness
             FROM activity a JOIN claims c ON c.id=a.claim_id
             WHERE a.kind IN ('duplicate_changed','parent_changed')
         ), required AS (
             SELECT sequence,run_id,issue_id,issue_version,claim_id FROM edits WHERE witness=issue_id
             UNION ALL
             SELECT e.sequence,e.run_id,p.issue_id,p.issue_version,
                    CASE WHEN p.issue_id=e.witness THEN e.claim_id END
             FROM edits e JOIN activity_related p ON p.sequence=e.sequence
             WHERE e.witness<>e.issue_id AND p.kind IN ('duplicate_changed','parent_changed')
         ), lifetimes AS MATERIALIZED ({CLAIM_LIFETIMES})
         SELECT NOT EXISTS (
             SELECT 1 FROM required e WHERE NOT EXISTS (
                 SELECT 1 FROM claims c JOIN lifetimes l ON l.claim_id=c.id
                 JOIN runs r ON r.id=c.run_id
                 WHERE c.run_id=e.run_id AND c.issue_id=e.issue_id
                   AND (e.claim_id IS NULL OR c.id=e.claim_id)
                   AND c.observed_version<e.issue_version AND l.starts=1 AND l.opened<e.sequence
                   AND l.opened>(
                       SELECT CASE WHEN kind='agent_started' AND run_id=r.id AND actor=r.id
                                        AND issue_id IS NULL AND claim_id IS NULL THEN sequence END
                       FROM activity WHERE sequence>r.agent_activity_cutoff
                       ORDER BY sequence LIMIT 1)
                   AND (r.settlement_sequence IS NULL OR e.sequence<r.settlement_sequence)
                   AND ((c.outcome IS NULL AND l.ends=0) OR (l.ends=1 AND l.closed>e.sequence))
                   AND c.state_entry=(
                       SELECT CASE WHEN sequence<e.sequence THEN issue_version END FROM activity
                       WHERE issue_id=e.issue_id AND issue_version<e.issue_version
                         AND kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
                       ORDER BY issue_version DESC LIMIT 1)
                   AND coalesce((
                       SELECT sequence>e.sequence FROM activity
                       WHERE issue_id=e.issue_id AND issue_version>=e.issue_version
                         AND kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
                       ORDER BY issue_version LIMIT 1), true)
             )
         )"),
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent duplicate claim lifetime");
    Ok(())
}

fn verify_handoff_blockers(db: &Connection) -> Result<()> {
    use anyhow::Context;
    use shunt::{context::parse_canonical_uuid, protocol::HandoffBlocker};

    // The writer stores one compact JSON entry per distinct direct blocker.
    // Bound each read by the largest snapshot this database could contain.
    const ENTRY_BYTES: i64 =
        br#"{"issue_id":"","canonical_issue_id":""}"#.len() as i64 + 2 * 36 + 1;
    let issues: i64 = db.query_row("SELECT count(*) FROM issues", [], |row| row.get(0))?;
    let limit = issues.saturating_mul(ENTRY_BYTES).saturating_add(1);
    let mut snapshots = db.prepare(
        "SELECT c.issue_id, CASE WHEN octet_length(h.blockers)<=? THEN h.blockers END
         FROM claim_handoffs h JOIN claims c ON c.id=h.claim_id",
    )?;
    let mut references = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM issues direct JOIN issues canonical
             ON direct.project_id=canonical.project_id
             WHERE direct.id=?1 AND canonical.id=?2)",
    )?;
    let mut rows = snapshots.query([limit])?;
    const ERROR: &str = "invalid claim handoff blockers";
    while let Some(row) = rows.next()? {
        let issue: String = row.get(0)?;
        let snapshot: String = row.get::<_, Option<String>>(1)?.context(ERROR)?;
        let blockers: Vec<HandoffBlocker> =
            serde_json::from_str(&snapshot).map_err(|_| anyhow::anyhow!(ERROR))?;
        ensure!(
            !blockers.is_empty()
                && blockers.windows(2).all(|b| b[0].issue_id < b[1].issue_id)
                && serde_json::to_string(&blockers)? == snapshot,
            ERROR
        );
        // Historical aliases and blocker relationships can change after release.
        for blocker in blockers {
            ensure!(
                blocker.issue_id != issue
                    && blocker.canonical_issue_id != issue
                    && parse_canonical_uuid(&blocker.issue_id).is_some()
                    && parse_canonical_uuid(&blocker.canonical_issue_id).is_some()
                    && references.query_row(
                        [&blocker.issue_id, &blocker.canonical_issue_id],
                        |row| row.get::<_, bool>(0)
                    )?,
                ERROR
            );
        }
    }
    Ok(())
}

fn verify_agent_launch_scopes(db: &Connection) -> Result<()> {
    use crate::store::agents::AgentLaunch;
    use shunt::context::parse_canonical_uuid;

    let mut runs = db.prepare(&format!(
        "WITH starts AS ({TYPED_AGENT_STARTS})
         SELECT r.agent_workflow,r.agent_state,r.launch,r.execution_id IS NOT NULL,r.id,
                r.agent_activity_cutoff,s.timestamp,
                CASE WHEN s.sequence IS NOT NULL THEN coalesce(
                   (SELECT max(sequence) FROM activity WHERE sequence<s.sequence),0
                ) END
         FROM runs r LEFT JOIN starts s ON s.run_id=r.id WHERE r.issue_id IS NULL"
    ))?;
    // The workflow head can advance after registration or admission. Resolve
    // the scope against the archived definition identified by the launch.
    let mut scope = db.prepare(
        "SELECT EXISTS(
            SELECT 1 FROM workflow_definitions d
            JOIN workflow_states s ON s.revision=d.revision
            WHERE d.workflow_id=?1 AND s.id=?2 AND d.revision=?3 AND s.kind='active'
         )",
    )?;
    let mut rows = runs.query([])?;
    while let Some(row) = rows.next()? {
        let workflow: String = row.get(0)?;
        let state: String = row.get(1)?;
        let launch: String = row.get(2)?;
        let admitted: bool = row.get(3)?;
        let launch: AgentLaunch = serde_json::from_str(&launch)
            .map_err(|_| anyhow::anyhow!("invalid stored agent launch"))?;
        let matches_graph: bool = scope.query_row(
            rusqlite::params![workflow, state, launch.workflow_revision],
            |row| row.get(0),
        )?;
        ensure!(
            matches_graph
                && parse_canonical_uuid(&workflow).is_some()
                && parse_canonical_uuid(&state).is_some()
                && launch.admitted_at.is_some() == admitted,
            "inconsistent frozen agent launch scope"
        );
        ensure!(
            crate::runner_registration::valid_name(&launch.runner_name)
                && shunt::runner_declaration::valid_harness(&launch.harness),
            "invalid frozen agent launch provenance"
        );
        let id: String = row.get(4)?;
        // Admission inserts its typed start directly after sampling the activity
        // high-water mark, in the same write transaction.
        let started_at: Option<i64> = row.get(6)?;
        let pre_start_high_water = if admitted && started_at == launch.admitted_at {
            row.get(7)?
        } else {
            None
        };
        crate::store::agents::verify_repository_context(
            db,
            &id,
            &launch,
            row.get(5)?,
            pre_start_high_water,
        )?;
    }
    Ok(())
}

fn verify_sibling_lifecycle(db: &Connection) -> Result<()> {
    // Match the registration, start, settlement, and stop written for the
    // same run. Stop evidence must be recorded after settlement of an admitted hold.
    use crate::store::agents::{INVALID_LIFECYCLE, LIFECYCLE_EVIDENCE};

    let consistent: bool = db.query_row(
        &format!("WITH lifecycle_runs AS MATERIALIZED (
            SELECT r.id,r.runner,r.execution_id,r.agent_state,r.settlement_sequence,
                   r.settlement_timestamp,r.agent_activity_cutoff,r.stop_pending,
                   r.finish IS NOT NULL AS finished,r.recovery,p.id IS NOT NULL AS known_project
            FROM runs r LEFT JOIN projects p ON p.id=r.agent_project
            WHERE r.issue_id IS NULL AND NOT EXISTS (
                SELECT 1 FROM configured_project configured WHERE configured.id=r.agent_project
            )
        ), evidence AS ({LIFECYCLE_EVIDENCE}
        ), claimed AS (
            SELECT c.id,count(*) AS events,
                   count(*) FILTER (WHERE a.actor=r.id AND a.run_id=r.id
                       AND a.issue_id=c.issue_id AND a.workflow_state=r.agent_state
                       AND a.issue_version=c.observed_version
                       AND a.sequence>e.started
                       AND (r.settlement_sequence IS NULL OR a.sequence<r.settlement_sequence)) AS exact
            FROM activity a JOIN claims c ON c.id=a.claim_id
            JOIN lifecycle_runs r ON r.id=c.run_id JOIN evidence e ON e.run_id=r.id
            WHERE a.kind='issue_claimed'
            GROUP BY c.id
        )
        SELECT NOT EXISTS (
            SELECT 1 FROM lifecycle_runs r LEFT JOIN evidence e ON e.run_id=r.id
            LEFT JOIN activity terminal ON terminal.sequence=r.settlement_sequence
            WHERE NOT r.known_project OR ({INVALID_LIFECYCLE})
        ) AND NOT EXISTS (
            SELECT 1 FROM lifecycle_runs r JOIN claims c ON c.run_id=r.id
            LEFT JOIN claimed a ON a.id=c.id
            WHERE a.events IS NOT 1 OR a.exact IS NOT 1
        )"),
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent sibling run lifecycle");
    Ok(())
}

pub(super) fn verify_comments(db: &Connection) -> Result<()> {
    // Admission records the activity cutoff before inserting the start event.
    // A settled run retains its execution ID, so verify the comment against
    // that start and the verified settlement. For integration comments this
    // checks the actor and routed issue for route-authorized comments.
    // For grant-authorized comments, issue_metadata::verify checks the
    // edit-issue grant witness. In either case the credential is checked
    // at the recorded event sequence.
    let consistent: bool = db.query_row(
        "WITH starts AS (
            SELECT run_id,min(sequence) AS sequence
            FROM activity WHERE kind='agent_started' AND actor=run_id
                              AND issue_id IS NULL AND claim_id IS NULL
            GROUP BY run_id HAVING count(*)=1
        )
        SELECT NOT EXISTS(
            SELECT 1 FROM issue_comments c LEFT JOIN activity a ON a.sequence=c.sequence
            JOIN issues i ON i.id=c.issue_id
            LEFT JOIN runs r ON r.id=a.run_id
            LEFT JOIN starts s ON s.run_id=r.id
            WHERE a.kind IS NOT 'comment_added' OR a.issue_id IS NOT c.issue_id
               OR a.issue_version IS NOT c.issue_version OR a.claim_id IS NOT NULL
               OR a.action IS NOT NULL OR a.workflow_revision IS NOT NULL
               OR a.from_state IS NOT NULL OR a.from_entry_version IS NOT NULL
               OR CASE WHEN a.external_credential_id IS NOT NULL THEN
                        a.run_id IS NOT NULL OR CASE WHEN a.route_grant_id IS NULL THEN
                          a.route_actor IS NOT NULL OR a.route_project_id IS NOT NULL
                        ELSE a.route_project_id IS NOT i.project_id OR NOT EXISTS (
                            SELECT 1 FROM integration_key_history h
                            JOIN integration_key k ON k.id=h.integration_id
                            JOIN external_project_grants g ON g.integration_id=k.id AND g.grant_id=a.route_grant_id
                            JOIN actor_route_activity audience
                              ON (audience.sequence,audience.issue_id,audience.grant_id,audience.project_id)
                               = (a.sequence,c.issue_id,g.grant_id,i.project_id)
                            JOIN workflow_states state ON (state.revision,state.id)=(a.definition_revision,a.workflow_state)
                            WHERE h.credential_id=a.external_credential_id AND k.actor=a.route_actor
                              AND a.actor=('external:'||k.actor) AND audience.related=0 AND state.kind='active')
                        END
                       ELSE a.route_actor IS NOT NULL OR a.route_project_id IS NOT NULL OR a.route_grant_id IS NOT NULL
                         OR CASE WHEN a.run_id IS NULL THEN NOT EXISTS(
                              SELECT 1 FROM instance_users u WHERE u.id=a.actor
                              AND (u.id='user' OR (u.grant_sequence<a.sequence
                                   AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence))))
                            ELSE a.actor IS NOT a.run_id OR r.id IS NULL OR r.issue_id IS NOT NULL
                                 OR r.execution_id IS NULL OR r.agent_project IS NOT i.project_id
                                 OR r.agent_activity_cutoff IS NULL OR s.sequence IS NULL
                                 OR s.sequence<=r.agent_activity_cutoff OR s.sequence>=a.sequence
                                 OR (r.settlement_sequence IS NOT NULL AND a.sequence>=r.settlement_sequence)
                         END
                  END
        ) AND NOT EXISTS (
            SELECT 1 FROM activity a WHERE a.kind='comment_added'
              AND NOT EXISTS(SELECT 1 FROM issue_comments c WHERE c.sequence=a.sequence)
        )",
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent comment activity");
    let consistent: bool = db.query_row(
        "WITH history AS (
            SELECT e.*,
                   row_number() OVER revisions AS step,
                   lag(e.sequence,1,c.sequence) OVER revisions AS previous_sequence,
                   lag(e.issue_version,1,c.issue_version) OVER revisions AS previous_issue_version,
                   c.sequence AS original_sequence
            FROM issue_comment_edits e
            JOIN issue_comments c ON c.issue_id=e.issue_id AND c.issue_version=e.comment_version
            WINDOW revisions AS (PARTITION BY e.issue_id,e.comment_version ORDER BY e.revision)
        )
        SELECT NOT EXISTS (
            SELECT 1 FROM history e
            JOIN issues i ON i.id=e.issue_id
            JOIN activity original ON original.sequence=e.original_sequence
            LEFT JOIN activity edit ON edit.sequence=e.sequence
            WHERE e.revision<>e.step+1 OR e.sequence<=e.previous_sequence
               OR e.issue_version<=e.previous_issue_version OR e.issue_version>i.version
               OR edit.kind IS NOT 'comment_edited' OR edit.issue_id IS NOT e.issue_id
               OR edit.issue_version IS NOT e.issue_version OR edit.actor IS NOT original.actor
               OR edit.comment_version IS NOT e.comment_version
               OR original.run_id IS NOT NULL OR edit.run_id IS NOT NULL OR edit.claim_id IS NOT NULL
               OR original.external_credential_id IS NOT NULL
               OR edit.external_credential_id IS NOT NULL OR edit.route_actor IS NOT NULL
               OR edit.action IS NOT NULL OR edit.workflow_revision IS NOT NULL
               OR edit.from_state IS NOT NULL OR edit.from_entry_version IS NOT NULL
               OR EXISTS(SELECT 1 FROM issue_comments other
                         WHERE other.issue_id=e.issue_id AND other.issue_version=e.issue_version)
               OR EXISTS(SELECT 1 FROM activity_related related WHERE related.sequence=e.sequence)
               OR NOT EXISTS(
                   SELECT 1 FROM instance_users u WHERE u.id=edit.actor
                   AND (u.id='user' OR (u.grant_sequence<edit.sequence
                        AND (u.revoke_sequence IS NULL OR u.revoke_sequence>edit.sequence))))
        ) AND NOT EXISTS (
            SELECT 1 FROM activity edit WHERE edit.kind='comment_edited'
              AND NOT EXISTS(SELECT 1 FROM issue_comment_edits e WHERE e.sequence=edit.sequence)
        )",
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent comment edit activity");
    let mut stmt = db.prepare(
        "SELECT 'original comment',request_id,body FROM issue_comments
         UNION ALL SELECT 'comment edit',request_id,body FROM issue_comment_edits",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        let request_id: String = row.get(1)?;
        let body: String = row.get(2)?;
        ensure!(
            uuid::Uuid::parse_str(&request_id).is_ok_and(|id| id.to_string() == request_id)
                && crate::issue_comments::validate_body(&body).is_ok(),
            "invalid {kind} record"
        );
    }
    Ok(())
}

pub(super) fn verify_pending_cancellations(db: &Connection) -> Result<()> {
    // Group all owner events for both checks, including events without a receipt.
    // Receipts store base versions and events store resulting versions. Sequence
    // orders cancel and resume even when the wall clock moves backward.
    let consistent: bool = db.query_row(
        "WITH owner_events AS (
            SELECT a.run_id,a.issue_id,
                   count(*) FILTER (WHERE a.kind='run_cancelled_before_start') AS cancels,
                   min(a.sequence) FILTER (WHERE a.kind='run_cancelled_before_start') AS cancel_sequence,
                   count(*) FILTER (WHERE a.kind='issue_resumed') AS resumes,
                   min(a.sequence) FILTER (WHERE a.kind='issue_resumed') AS resume_sequence
            FROM activity a
            WHERE EXISTS(SELECT 1 FROM instance_users u WHERE u.id=a.actor AND
                        (u.id='user' OR (u.grant_sequence<a.sequence
                        AND (u.revoke_sequence IS NULL OR u.revoke_sequence>a.sequence))))
              AND a.kind IN ('run_cancelled_before_start','issue_resumed')
            GROUP BY a.run_id,a.issue_id
        )
        SELECT NOT EXISTS(
            SELECT 1 FROM pending_cancellations p JOIN runs r ON r.id=p.run_id
            LEFT JOIN owner_events e ON e.run_id=r.id AND e.issue_id=r.issue_id
            LEFT JOIN activity cancel ON cancel.sequence=e.cancel_sequence
            LEFT JOIN activity resume ON resume.sequence=e.resume_sequence
            WHERE r.recovery IS NOT 'cancelled_before_start'
               OR e.cancels IS NOT 1
               OR cancel.sequence IS NOT r.settlement_sequence
               OR cancel.timestamp IS NOT r.settlement_timestamp
               OR cancel.issue_version IS NOT p.cancel_base_version+1
               OR cancel.workflow_state IS NOT json_extract(r.launch,'$.workflow_state')
               OR e.resumes IS NOT (p.resume_base_version IS NOT NULL)
               OR (p.resume_base_version IS NOT NULL AND (
                    resume.sequence<=cancel.sequence
                    OR resume.issue_version IS NOT p.resume_base_version+1
                    OR resume.workflow_state IS NOT cancel.workflow_state
               ))
        ) AND NOT EXISTS(
            SELECT 1 FROM owner_events e
            LEFT JOIN runs r ON r.id=e.run_id AND r.issue_id=e.issue_id
            LEFT JOIN pending_cancellations p ON p.run_id=r.id
            WHERE p.run_id IS NULL
        )",
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent pending cancellation activity");
    Ok(())
}

pub(super) fn verify_context_and_journals(db: &Connection) -> Result<()> {
    use anyhow::Context;
    use shunt::context::{
        ContextKind, ContextPayload, ContextScope, JOURNAL_BODY_LIMIT, parse_canonical_uuid,
        validate_actor, validate_and_canonicalize_payload, validate_id, validate_item_name,
        validate_journal_entry, validate_journal_rewrite_body,
    };

    let context_ok: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM context_items i
            LEFT JOIN context_item_versions v ON v.item_id = i.id AND v.revision = 1
            WHERE v.item_id IS NULL
        ) AND NOT EXISTS(
            SELECT 1 FROM context_item_versions v
            LEFT JOIN context_item_versions prev
              ON prev.item_id = v.item_id AND prev.revision = v.revision - 1
            WHERE v.revision > 1
              AND (
                  prev.item_id IS NULL
                  OR prev.activity_sequence >= v.activity_sequence
                  OR prev.payload IS NULL
              )
        ) AND NOT EXISTS(
            SELECT 1 FROM context_item_versions v
            LEFT JOIN activity a ON a.sequence = v.activity_sequence
            WHERE a.sequence IS NULL
               OR a.issue_id IS NOT NULL
               OR a.kind IS NOT (CASE WHEN v.payload IS NULL THEN 'context_item_deleted' ELSE 'context_item_updated' END)
               OR a.run_id IS NOT NULL
               OR a.workflow_state IS NOT NULL
               OR a.issue_version IS NOT NULL
               OR a.action IS NOT NULL
               OR a.from_state IS NOT NULL
               OR a.from_entry_version IS NOT NULL
               OR a.workflow_revision IS NOT NULL
               OR a.definition_revision IS NOT NULL
        ) AND NOT EXISTS(
            SELECT 1 FROM activity a
            LEFT JOIN context_item_versions v ON v.activity_sequence = a.sequence
            WHERE a.kind IN ('context_item_updated', 'context_item_deleted')
              AND (
                  v.activity_sequence IS NULL
                  OR a.issue_id IS NOT NULL
                  OR a.kind IS NOT (CASE WHEN v.payload IS NULL THEN 'context_item_deleted' ELSE 'context_item_updated' END)
              )
        )",
        [],
        |row| row.get(0),
    )?;
    ensure!(context_ok, "inconsistent context activity");

    struct ContextRow {
        item_id: String,
        kind: String,
        project_id: Option<String>,
        state_id: Option<String>,
        name: String,
        required: bool,
        content_bytes: Option<i64>,
        payload: Option<String>,
        actor: String,
    }
    let mut context_stmt = db.prepare(
        "SELECT v.item_id, i.kind, v.project_id, v.state_id, v.name, v.required,
                v.content_bytes, v.payload, a.actor
         FROM context_item_versions v
         JOIN context_items i ON i.id = v.item_id
         JOIN activity a ON a.sequence = v.activity_sequence",
    )?;
    let mut context_rows = context_stmt.query([])?;
    while let Some(row) = context_rows.next()? {
        let row = ContextRow {
            item_id: row.get(0)?,
            kind: row.get(1)?,
            project_id: row.get(2)?,
            state_id: row.get(3)?,
            name: row.get(4)?,
            required: row.get(5)?,
            content_bytes: row.get(6)?,
            payload: row.get(7)?,
            actor: row.get(8)?,
        };
        ensure!(
            parse_canonical_uuid(&row.item_id).is_some(),
            "non-canonical context item ID"
        );
        let kind = ContextKind::parse(&row.kind).context("invalid stored context kind")?;
        validate_actor(&row.actor).map_err(anyhow::Error::msg)?;
        let state_uuid = row
            .state_id
            .as_deref()
            .map(|raw| parse_canonical_uuid(raw).context("non-canonical context state ID"))
            .transpose()?;
        ContextScope::from_ids(row.project_id, state_uuid)
            .validate()
            .map_err(anyhow::Error::msg)?;
        validate_item_name(kind, &row.name).map_err(anyhow::Error::msg)?;
        match row.payload.as_deref() {
            Some(raw) => {
                let decoded = ContextPayload::from_storage_json(kind, raw)
                    .context("invalid stored context payload JSON")?;
                let mut canonical = decoded.clone();
                validate_and_canonicalize_payload(&mut canonical).map_err(anyhow::Error::msg)?;
                ensure!(canonical == decoded, "non-canonical stored context payload");
                let (expected_required, expected_bytes) = canonical.metadata(&row.name);
                ensure!(
                    row.required == expected_required
                        && row.content_bytes == Some(i64::try_from(expected_bytes)?),
                    "inconsistent context payload metadata"
                );
            }
            None => {
                ensure!(
                    row.required && row.content_bytes.is_none(),
                    "inconsistent deleted context metadata"
                );
            }
        }
    }

    let journals_ok: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM journals j
            LEFT JOIN journal_versions v
              ON v.project_id = j.project_id
             AND v.state_id = j.state_id
             AND v.version = (
                 SELECT max(m.version) FROM journal_versions m
                 WHERE m.project_id = j.project_id AND m.state_id = j.state_id
             )
            WHERE v.version IS NULL
               OR v.version IS NOT j.version
               OR v.activity_sequence IS NOT j.activity_sequence
               OR v.body IS NOT j.body
        ) AND NOT EXISTS(
            SELECT 1 FROM journal_versions v
            LEFT JOIN journal_versions prev
              ON prev.project_id = v.project_id
             AND prev.state_id = v.state_id
             AND prev.version = v.version - 1
            WHERE v.version > 1
              AND (
                  prev.version IS NULL
                  OR prev.activity_sequence >= v.activity_sequence
              )
        ) AND NOT EXISTS(
            SELECT 1 FROM journal_versions v
            LEFT JOIN activity a ON a.sequence = v.activity_sequence
            WHERE a.sequence IS NULL
               OR a.issue_id IS NOT NULL
               OR a.kind IS NOT 'journal_updated'
               OR a.actor IS NOT v.actor
               OR a.run_id IS NOT NULL
               OR a.workflow_state IS NOT NULL
               OR a.issue_version IS NOT NULL
               OR a.action IS NOT NULL
               OR a.from_state IS NOT NULL
               OR a.from_entry_version IS NOT NULL
               OR a.workflow_revision IS NOT NULL
               OR a.definition_revision IS NOT NULL
        ) AND NOT EXISTS(
            SELECT 1 FROM activity a
            LEFT JOIN journal_versions v ON v.activity_sequence = a.sequence
            WHERE a.kind = 'journal_updated'
              AND (v.activity_sequence IS NULL OR a.issue_id IS NOT NULL)
        )",
        [],
        |row| row.get(0),
    )?;
    ensure!(journals_ok, "inconsistent journal activity");

    struct JournalRow {
        project_id: String,
        state_id: String,
        operation: String,
        actor: String,
        request_id: String,
        base_version: Option<i64>,
        appended_entry: Option<String>,
        body: String,
    }
    let mut journal_stmt = db.prepare(
        "SELECT project_id, state_id, operation, actor, request_id, base_version, appended_entry, body
         FROM journal_versions",
    )?;
    let mut journal_rows = journal_stmt.query([])?;
    while let Some(row) = journal_rows.next()? {
        let row = JournalRow {
            project_id: row.get(0)?,
            state_id: row.get(1)?,
            operation: row.get(2)?,
            actor: row.get(3)?,
            request_id: row.get(4)?,
            base_version: row.get(5)?,
            appended_entry: row.get(6)?,
            body: row.get(7)?,
        };
        validate_id(&row.project_id, "invalid journal project ID").map_err(anyhow::Error::msg)?;
        ensure!(
            parse_canonical_uuid(&row.state_id).is_some(),
            "non-canonical journal state ID"
        );
        ensure!(
            parse_canonical_uuid(&row.request_id).is_some(),
            "non-canonical journal request ID"
        );
        validate_actor(&row.actor).map_err(anyhow::Error::msg)?;
        match row.operation.as_str() {
            "append" => {
                let entry = row
                    .appended_entry
                    .as_deref()
                    .context("missing journal append entry")?;
                validate_journal_entry(entry).map_err(anyhow::Error::msg)?;
                ensure!(
                    row.base_version.is_none()
                        && !row.body.contains('\0')
                        && !row.body.trim().is_empty()
                        && row.body.len() <= JOURNAL_BODY_LIMIT,
                    "invalid journal append body"
                );
            }
            "rewrite" => {
                let base_version = row
                    .base_version
                    .context("missing journal rewrite base_version")?;
                ensure!(
                    row.appended_entry.is_none() && base_version >= 0,
                    "invalid journal rewrite metadata"
                );
                validate_journal_rewrite_body(&row.body, base_version)
                    .map_err(anyhow::Error::msg)?;
            }
            _ => anyhow::bail!("invalid stored journal operation"),
        }
    }
    Ok(())
}
