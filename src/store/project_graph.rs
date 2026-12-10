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
                grant.scope != GrantScope::Revoked && capability.allows(&grant.capabilities)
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
    pub(super) fn require_issue(&self, tx: &Transaction<'_>, issue: &str) -> Result<()> {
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
                    a.edit_relations AND a.blocker_issue IS NOT NULL AND a.blocker_issue<>a.issue_id
                    AND a.old_target IS NULL AND a.new_target IS NULL AND a.revoked_claim IS NULL AND a.run_id IS NULL
                    AND EXISTS(SELECT 1 FROM activity_related r WHERE r.sequence=a.sequence
                        AND r.issue_id=a.blocker_issue AND r.kind=a.kind AND r.run_id IS NULL)
                    AND NOT EXISTS(SELECT 1 FROM activity_related r WHERE r.sequence=a.sequence
                        AND r.issue_id<>a.blocker_issue)
                 WHEN a.kind='duplicate_changed' THEN
                    a.edit_relations AND a.blocker_issue IS NULL AND a.revoked_claim IS NULL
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
                            AND r.issue_id=e.issue AND r.kind='duplicate_changed'))
                    AND NOT EXISTS(SELECT 1 FROM activity_related r WHERE r.sequence=a.sequence
                        AND (r.kind NOT IN ('duplicate_changed','blocker_resolution_changed')
                            OR r.issue_id=a.issue_id
                            OR (r.kind='duplicate_changed'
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
               OR (a.scope='all' OR (a.scope='selected' AND EXISTS (
                   SELECT 1 FROM external_project_grant_members m
                   WHERE m.grant_id=a.grant_id AND m.project_id=i.project_id))) IS NOT TRUE
         ) AND NOT EXISTS (
            SELECT 1 FROM activity a LEFT JOIN external_issue_graph_audit g USING(sequence)
            WHERE a.kind IN ('blocking_relations_added','blocking_relations_removed','duplicate_changed',
                    'issue_manually_parked','issue_manual_park_cleared','issue_retry_resumed')
               AND a.actor GLOB 'external:*' AND g.sequence IS NULL
         )",
        [], |row| row.get(0),
    )?;
    anyhow::ensure!(valid, "invalid integration issue graph audit");
    Ok(())
}
