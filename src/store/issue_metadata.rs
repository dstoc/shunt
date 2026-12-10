//! Transactional authority and audit for issue metadata edits.
use super::*;
use crate::integration_grant::Capability;

#[derive(Clone, Copy)]
pub(super) enum Field {
    Text,
    Labels,
}

impl Field {
    fn capability(self) -> Capability {
        match self {
            Self::Text => Capability::EditIssue,
            Self::Labels => Capability::EditLabels,
        }
    }
}

pub(super) struct Editor {
    actor: String,
    external: Option<external_project_grants::ProjectGrant>,
}

impl Editor {
    pub(super) fn direct(actor: &str) -> Self {
        Self {
            actor: actor.into(),
            external: None,
        }
    }

    pub(super) fn authorize(
        tx: &Transaction<'_>,
        keys: &Keys,
        key: &str,
        project: Option<&str>,
        field: Field,
    ) -> Result<Self> {
        if crate::api_key::Kind::of(key) != Some(crate::api_key::Kind::Integration) {
            let principal = execution_access::direct_principal(tx, keys, key)?;
            return Ok(Self::direct(principal.id()));
        }

        let project = project.ok_or(Error::Unauthorized)?;
        let principal =
            integration_keys::authorize(tx, keys, integration_keys::Proof::Bearer(key))?;
        let grant = external_project_grants::project_grant_for(tx, principal, project)?
            .filter(|grant| field.capability().allows(&grant.grant.capabilities))
            .ok_or(Error::Unauthorized)?;
        let name = integration_keys::actor_name(tx, principal.integration)?;
        Ok(Self {
            actor: format!("external:{name}"),
            external: Some(grant),
        })
    }

    pub(super) fn record(&self, tx: &Transaction<'_>, issue: &str, kind: &str) -> Result<i64> {
        let credential = self
            .external
            .as_ref()
            .map(|grant| grant.principal.credential.to_string());
        let sequence = tx.query_row(
            "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,external_credential_id)
             SELECT ?,?,id,workflow_state,version,? FROM issues WHERE id=?
             RETURNING sequence",
            params![kind, self.actor, credential, issue],
            |r| r.get(0),
        )?;
        if let Some(grant) = &self.external {
            record_grant(tx, sequence, grant.grant.grant_id)?;
        }
        Ok(sequence)
    }
}

pub(super) fn record_grant(tx: &Transaction<'_>, sequence: i64, grant_id: Uuid) -> Result<()> {
    tx.execute(
        "INSERT INTO external_issue_metadata_audit(sequence,grant_id) VALUES(?,?)",
        params![sequence, grant_id.to_string()],
    )?;
    Ok(())
}

pub(super) fn verify(db: &Connection) -> anyhow::Result<()> {
    // integration_keys::verify independently verifies the exact credential
    // interval and actor. The witness here must name that actor's project
    // grant in force at the edit, not a future or superseded grant.
    let valid: bool = db.query_row(
        "SELECT NOT EXISTS (
           SELECT 1 FROM external_issue_metadata_audit m
           LEFT JOIN activity a ON a.sequence=m.sequence
           LEFT JOIN issues i ON i.id=a.issue_id
           LEFT JOIN external_project_grants g ON g.grant_id=m.grant_id
           LEFT JOIN integration_key_history key ON key.credential_id=a.external_credential_id
           LEFT JOIN integration_key author ON author.id=key.integration_id
           LEFT JOIN activity created ON created.project_id=i.project_id
              AND created.project_default_workflow_revision=1 AND created.kind='project_created'
           WHERE a.valid_subject IS NOT 1 OR g.sequence IS NULL OR key.integration_id IS NULL
              OR key.integration_id IS NOT g.integration_id
              OR a.actor IS NOT ('external:'||author.actor)
              OR a.run_id IS NOT NULL OR a.claim_id IS NOT NULL
              OR a.route_actor IS NOT NULL OR a.route_project_id IS NOT NULL OR a.route_grant_id IS NOT NULL
              OR a.action IS NOT NULL OR a.from_state IS NOT NULL OR a.from_entry_version IS NOT NULL
              OR a.workflow_revision IS NOT NULL OR a.definition_revision IS NULL
              OR a.issue_version IS NULL OR a.issue_version<=1 OR a.issue_version>i.version
              OR (a.workflow_state IS NOT NULL AND NOT EXISTS(
                 SELECT 1 FROM workflow_states s
                 WHERE (s.revision,s.id)=(a.definition_revision,a.workflow_state)))
              OR g.sequence>=a.sequence OR created.sequence IS NULL OR created.sequence>=a.sequence
              OR EXISTS (
                 SELECT 1 FROM external_project_grants successor
                 WHERE successor.integration_id=g.integration_id AND successor.generation=g.generation+1
                    AND successor.sequence<=a.sequence)
              OR (g.scope='all' OR (g.scope='selected' AND EXISTS(
                 SELECT 1 FROM external_project_grant_members p
                 WHERE (p.grant_id,p.project_id)=(g.grant_id,i.project_id)))) IS NOT TRUE
              OR (CASE a.kind
                   WHEN 'issue_edited' THEN g.edit_issue
                   WHEN 'comment_added' THEN g.edit_issue
                   WHEN 'issue_labels_added' THEN (g.edit_labels OR g.edit_issue)
                   WHEN 'issue_labels_removed' THEN (g.edit_labels OR g.edit_issue)
                   ELSE FALSE END) IS NOT TRUE
         ) AND NOT EXISTS (
           SELECT 1 FROM activity a LEFT JOIN external_issue_metadata_audit m USING(sequence)
           WHERE (a.kind IN ('issue_edited','issue_labels_added','issue_labels_removed')
                  OR (a.kind='comment_added' AND a.route_grant_id IS NULL))
             AND substr(a.actor,1,9)='external:' AND m.sequence IS NULL
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(valid, "invalid integration issue metadata audit");
    Ok(())
}
