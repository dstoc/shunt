//! Transactional authority and audit for delegated issue relations and parking.

use super::*;
use crate::integration_grant::Capability;
use external_project_grants::{GrantObservation, GrantScope};
use integration_keys::{Principal, Proof};

pub(super) struct Editor {
    actor: String,
    external: Option<(Principal, GrantObservation)>,
}

pub(super) enum Operands<'a> {
    Blocker(&'a str),
    Duplicate {
        old: Option<&'a str>,
        new: Option<&'a str>,
    },
    Park(Option<&'a str>),
}

impl Editor {
    pub(super) fn authorize(
        tx: &Transaction<'_>,
        keys: &Keys,
        key: &str,
        capability: Capability,
    ) -> Result<Self> {
        if crate::api_key::Kind::of(key) != Some(crate::api_key::Kind::Integration) {
            let direct = execution_access::direct_principal(tx, keys, key)?;
            return Ok(Self {
                actor: direct.id().to_owned(),
                external: None,
            });
        }
        let principal = integration_keys::authorize(tx, keys, Proof::Bearer(key))?;
        let grant = external_project_grants::latest_grant(tx, principal.integration)?
            .filter(|grant| {
                grant.scope != GrantScope::Revoked
                    && (capability.allows(&grant.capabilities)
                        || capability == Capability::EditIssueRelations)
            })
            .ok_or(Error::Unauthorized)?;
        let actor = format!(
            "external:{}",
            integration_keys::actor_name(tx, principal.integration)?
        );
        Ok(Self {
            actor,
            external: Some((principal, grant)),
        })
    }

    pub(super) fn actor(&self) -> &str {
        &self.actor
    }

    pub(super) fn delegated(&self) -> bool {
        self.external.is_some()
    }

    pub(super) fn conceal_missing(&self, error: Error) -> Error {
        match error {
            Error::Missing if self.delegated() => Error::Unauthorized,
            error => error,
        }
    }

    pub(super) fn require_project<'p>(
        &self,
        tx: &Transaction<'_>,
        project: Option<&'p str>,
    ) -> Result<&'p str> {
        if let Some((_, grant)) = &self.external {
            let project = project.ok_or(Error::Unauthorized)?;
            if !grant.allows_project(tx, project)? {
                return Err(Error::Unauthorized);
            }
            return Ok(project);
        }
        let project = project.unwrap_or(agent_work::PROJECT);
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?)",
            [project],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(Error::Missing);
        }
        Ok(project)
    }

    // The transaction containing the edit holds both the resolved project and
    // the observed grant constant. A granted UUID is not a canonical lookup.
    pub(super) fn issue_project(&self, tx: &Transaction<'_>, issue: &str) -> Result<String> {
        let project: String = tx
            .query_row("SELECT project_id FROM issues WHERE id=?", [issue], |r| {
                r.get(0)
            })
            .optional()?
            .ok_or_else(|| self.conceal_missing(Error::Missing))?;
        if let Some((_, grant)) = &self.external
            && !grant.allows_project(tx, &project)?
        {
            return Err(Error::Unauthorized);
        }
        Ok(project)
    }

    pub(super) fn requires_route(&self) -> bool {
        self.external
            .as_ref()
            .is_some_and(|(_, grant)| !Capability::EditIssueRelations.allows(&grant.capabilities))
    }

    // Check the actual direct operands before even returning a no-op. A
    // retarget changes two edges, so either the alias or both targets must
    // be routed here. A write can withdraw these routes in this transaction.
    pub(super) fn require_edges<'a>(
        &self,
        tx: &Transaction<'_>,
        project: &str,
        primary: &str,
        peers: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let Some((principal, grant)) = &self.external else {
            return Ok(());
        };
        if !self.requires_route() {
            return Ok(());
        }
        let actor = integration_keys::actor_name(tx, principal.integration)?;
        let routed = |id: &str| {
            transitions::current_integration_route(
                tx,
                parse_id(id)?,
                project,
                &actor,
                grant.grant_id,
            )
        };
        match routed(primary) {
            Ok(_) => return Ok(()),
            Err(Error::Unauthorized) => (),
            Err(err) => return Err(err),
        }
        for peer in peers {
            routed(peer)?;
        }
        Ok(())
    }

    pub(super) fn record(
        &self,
        tx: &Transaction<'_>,
        sequence: i64,
        operands: Operands<'_>,
    ) -> Result<()> {
        let Some((principal, grant)) = &self.external else {
            return Ok(());
        };
        let (blocker, old, new, revoked) = match operands {
            Operands::Blocker(peer) => (Some(peer), None, None, None),
            Operands::Duplicate { old, new } => (None, old, new, None),
            Operands::Park(revoked) => (None, None, None, revoked),
        };
        tx.execute(
            "UPDATE activity SET external_credential_id=? WHERE sequence=?",
            params![principal.credential.to_string(), sequence],
        )?;
        tx.execute(
            "INSERT INTO external_issue_graph_audit(sequence,grant_id,blocker_issue,old_target,new_target,revoked_claim)
             VALUES(?,?,?,?,?,?)",
            params![sequence, grant.grant_id.to_string(), blocker, old, new, revoked],
        )?;
        Ok(())
    }
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    // Related events report consequences as well as operands. Only the IDs in
    // the audit row carry the integration's authority; a derived dependent
    // must never become a new authorized edge or a claim revocation.
    // Version writes emit the primary exit immediately before the event,
    // then at most one exit per related issue. Match the exact grant,
    // endpoint and resulting version within that batch, never a later route.
    let valid: bool = db.query_row(
        "WITH audited AS (
            SELECT m.*, a.kind, a.issue_id, a.actor, a.claim_id, a.run_id,
                   a.issue_version, a.external_credential_id, a.valid_subject, a.timestamp, i.version,
                   i.project_id AS primary_project, g.scope, g.integration_id, g.generation,
                   g.sequence AS granted, (g.edit_issue_relations OR g.edit_issue) AS edit_relations, g.park_issue
            FROM external_issue_graph_audit m
            LEFT JOIN activity a USING(sequence)
            LEFT JOIN issues i ON i.id=a.issue_id
            LEFT JOIN external_project_grants g USING(grant_id)
         ), operands AS (
            SELECT sequence,issue_id AS issue FROM audited
            UNION ALL SELECT sequence,blocker_issue FROM audited WHERE blocker_issue IS NOT NULL
            UNION ALL SELECT sequence,old_target FROM audited WHERE old_target IS NOT NULL
            UNION ALL SELECT sequence,new_target FROM audited WHERE new_target IS NOT NULL
         ), routed AS MATERIALIZED (
            SELECT a.sequence, e.issue FROM audited a JOIN operands e USING(sequence)
            LEFT JOIN activity_related r ON r.sequence=a.sequence AND r.issue_id=e.issue
            JOIN activity x ON x.sequence BETWEEN a.sequence-1 AND a.sequence+
                (SELECT count(*) FROM activity_related batch WHERE batch.sequence=a.sequence)
              AND x.issue_id=e.issue AND x.kind='route_exited' AND x.actor='server'
            JOIN actor_route_activity audience ON audience.sequence=x.sequence
              AND audience.issue_id=e.issue AND audience.grant_id=a.grant_id
              AND audience.project_id=a.primary_project AND audience.related=0
            WHERE NOT a.edit_relations AND (
                (e.issue=a.issue_id AND x.sequence=a.sequence-1 AND x.issue_version=a.issue_version)
                OR (e.issue<>a.issue_id AND x.issue_version=r.issue_version
                    AND x.sequence>a.sequence
                    AND NOT EXISTS (SELECT 1 FROM activity intervening
                         WHERE intervening.sequence>a.sequence AND intervening.sequence<x.sequence
                           AND intervening.kind<>'route_exited')))
         )
         SELECT NOT EXISTS (
            SELECT 1 FROM audited a
            LEFT JOIN integration_key_history k ON k.credential_id=a.external_credential_id
            LEFT JOIN integration_key author ON author.id=k.integration_id
            WHERE a.valid_subject IS NOT 1 OR a.issue_id IS NULL OR a.granted IS NULL
               OR a.actor IS NOT ('external:'||author.actor)
               OR k.integration_id IS NOT a.integration_id OR k.sequence>=a.sequence
               OR k.credential_id IS NOT (
                   SELECT h.credential_id FROM integration_key_history h
                   WHERE h.integration_id=a.integration_id AND h.sequence<a.sequence
                   ORDER BY h.generation DESC LIMIT 1)
               OR a.granted>=a.sequence OR a.claim_id IS NOT NULL
               OR a.issue_version IS NULL OR a.issue_version<=1 OR a.issue_version>a.version
               OR EXISTS (
                   SELECT 1 FROM external_project_grants next
                   WHERE next.integration_id=a.integration_id AND next.generation=a.generation+1
                     AND next.sequence<=a.sequence)
               OR CASE
                 WHEN a.kind IN ('blocking_relations_added','blocking_relations_removed') THEN
                    a.blocker_issue IS NOT NULL AND a.blocker_issue<>a.issue_id
                    AND a.old_target IS NULL AND a.new_target IS NULL AND a.revoked_claim IS NULL AND a.run_id IS NULL
                    AND EXISTS(SELECT 1 FROM activity_related r WHERE r.sequence=a.sequence
                        AND r.issue_id=a.blocker_issue AND r.kind=a.kind AND r.run_id IS NULL)
                    AND NOT EXISTS(SELECT 1 FROM activity_related r WHERE r.sequence=a.sequence
                        AND r.issue_id<>a.blocker_issue AND (r.kind<>'blocker_resolution_changed' OR r.run_id IS NOT NULL OR (SELECT project_id FROM issues WHERE id=r.issue_id)<>a.primary_project))
                 WHEN a.kind IN ('duplicate_changed','parent_changed') THEN
                    a.blocker_issue IS NULL AND a.revoked_claim IS NULL
                    AND (a.old_target IS NOT NULL OR a.new_target IS NOT NULL)
                    AND a.old_target IS NOT a.issue_id AND a.new_target IS NOT a.issue_id
                    AND (a.run_id IS NULL OR EXISTS(
                        SELECT 1 FROM runs settled
                        WHERE settled.id=a.run_id AND settled.issue_id=a.issue_id
                          AND settled.execution_id IS NULL AND settled.finish IS NULL
                          AND settled.settlement_sequence=a.sequence AND settled.settlement_timestamp=a.timestamp
                          AND settled.recovery=CASE WHEN a.new_target IS NOT NULL THEN 'duplicate_before_start'
                                                   ELSE 'blocked_before_start' END))
                    AND NOT EXISTS(SELECT 1 FROM operands e JOIN issues peer ON peer.id=e.issue
                        WHERE e.sequence=a.sequence AND peer.project_id<>a.primary_project)
                    AND NOT EXISTS(SELECT 1 FROM operands e WHERE e.sequence=a.sequence AND e.issue<>a.issue_id
                        AND NOT EXISTS(SELECT 1 FROM activity_related r WHERE r.sequence=a.sequence
                            AND r.issue_id=e.issue AND r.kind=a.kind))
                    AND NOT EXISTS(SELECT 1 FROM activity_related r WHERE r.sequence=a.sequence
                        AND (r.kind NOT IN (a.kind,'blocker_resolution_changed')
                            OR r.issue_id=a.issue_id
                            OR (r.kind=a.kind
                                AND r.issue_id IS NOT a.old_target AND r.issue_id IS NOT a.new_target)
                            OR (r.run_id IS NOT NULL AND NOT EXISTS(
                                SELECT 1 FROM runs settled
                                WHERE settled.id=r.run_id AND settled.issue_id=r.issue_id
                                  AND settled.execution_id IS NULL AND settled.finish IS NULL
                                  AND settled.settlement_sequence=a.sequence AND settled.settlement_timestamp=a.timestamp
                                  AND settled.recovery IN ('blocked_before_start','duplicate_before_start')))))
                 WHEN a.kind IN ('issue_manually_parked','issue_manual_park_cleared','issue_retry_resumed') THEN
                    a.park_issue AND a.blocker_issue IS NULL AND a.old_target IS NULL AND a.new_target IS NULL AND a.run_id IS NULL
                    AND NOT EXISTS(SELECT 1 FROM activity_related r WHERE r.sequence=a.sequence)
                    AND (a.revoked_claim IS NULL OR (a.kind='issue_manually_parked' AND EXISTS (
                         SELECT 1 FROM activity ended JOIN claims claim ON claim.id=ended.claim_id
                         WHERE ended.sequence=a.sequence+1 AND ended.kind='claim_revoked' AND ended.actor=a.actor
                           AND ended.issue_id=a.issue_id AND ended.issue_version=a.issue_version
                           AND claim.id=a.revoked_claim AND claim.issue_id=a.issue_id
                           AND ended.run_id=claim.run_id AND claim.outcome='revoked')))
                 ELSE FALSE END IS NOT TRUE
         ) AND NOT EXISTS (
            SELECT 1 FROM operands e JOIN audited a USING(sequence)
            LEFT JOIN issues i ON i.id=e.issue
            LEFT JOIN activity created ON created.project_id=i.project_id
               AND created.project_default_workflow_revision=1 AND created.kind='project_created'
            WHERE i.id IS NULL OR created.sequence IS NULL OR created.sequence>=a.sequence
               OR (NOT a.edit_relations AND e.issue<>a.issue_id AND
                   (i.project_id<>a.primary_project OR NOT EXISTS (
                       SELECT 1 FROM routed w WHERE w.sequence=e.sequence AND w.issue IN (a.issue_id,e.issue))))
               OR (a.scope='all' OR (a.scope='selected' AND EXISTS (
                   SELECT 1 FROM external_project_grant_members m
                   WHERE m.grant_id=a.grant_id AND m.project_id=i.project_id))) IS NOT TRUE
         ) AND NOT EXISTS (
            SELECT 1 FROM activity a LEFT JOIN external_issue_graph_audit g USING(sequence)
            WHERE a.kind IN ('blocking_relations_added','blocking_relations_removed','duplicate_changed','parent_changed',
                    'issue_manually_parked','issue_manual_park_cleared','issue_retry_resumed')
               AND a.actor GLOB 'external:*' AND g.sequence IS NULL
         )",
        [], |row| row.get(0),
    )?;
    anyhow::ensure!(valid, "invalid integration issue graph audit");
    Ok(())
}
