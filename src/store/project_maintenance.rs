//! Authority for project context and journals, independent of issue routing.
use super::*;
use crate::integration_grant::Capability as IntegrationCapability;
use external_project_grants::ProjectGrant;

#[derive(Clone, Copy)]
pub(super) enum Capability {
    Context,
    Journal,
}

impl Capability {
    fn manage(self) -> IntegrationCapability {
        match self {
            Self::Context => IntegrationCapability::ManageContext,
            Self::Journal => IntegrationCapability::ManageJournals,
        }
    }

    fn read(self) -> IntegrationCapability {
        match self {
            Self::Context => IntegrationCapability::ReadContext,
            Self::Journal => IntegrationCapability::ReadJournals,
        }
    }
}

enum ProjectAuthority {
    Member(String),
    Integration(ProjectGrant),
}

// This checks the credential and scope, not a capability. A caller must
// finish its own read or write authority check in this same transaction.
fn project_authority(
    db: &Connection,
    keys: &Keys,
    key: &str,
    project: Option<&str>,
) -> Result<ProjectAuthority> {
    match execution_access::direct_principal(db, keys, key) {
        Ok(principal) => {
            let exists: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?)",
                [project.unwrap_or(agent_work::PROJECT)],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(Error::Missing);
            }
            return Ok(ProjectAuthority::Member(principal.id().into()));
        }
        Err(Error::Unauthorized) => {}
        Err(error) => return Err(error),
    }
    let project = project.ok_or(Error::Unauthorized)?;
    let principal = integration_keys::authorize(db, keys, integration_keys::Proof::Bearer(key))?;
    let grant = external_project_grants::project_grant_for(db, principal, project)?
        .ok_or(Error::Unauthorized)?;
    Ok(ProjectAuthority::Integration(grant))
}

/// True for members, whose ordinary project context view also includes
/// shared context. A project-scoped integration read never includes it.
pub(super) fn authorize_project_read(
    db: &Connection,
    keys: &Keys,
    key: &str,
    project: Option<&str>,
    capability: Capability,
) -> Result<bool> {
    match project_authority(db, keys, key, project)? {
        ProjectAuthority::Member(_) => Ok(true),
        ProjectAuthority::Integration(grant)
            if grant.grant.capabilities.contains(&capability.manage())
                || grant.grant.capabilities.contains(&capability.read()) =>
        {
            Ok(false)
        }
        ProjectAuthority::Integration(_) => Err(Error::Unauthorized),
    }
}

pub(super) fn authorize_shared_context_read(
    tx: &Transaction<'_>,
    keys: &Keys,
    key: &str,
) -> Result<()> {
    if crate::api_key::Kind::of(key) == Some(crate::api_key::Kind::Integration) {
        external_project_grants::read_grant(
            tx,
            keys,
            key,
            IntegrationCapability::ReadSharedContext,
        )?;
    } else {
        execution_access::direct_principal(tx, keys, key)?;
    }
    Ok(())
}

pub(super) struct Maintainer {
    actor: String,
    grant: Option<ProjectGrant>,
}

impl Maintainer {
    pub(super) fn authorize(
        db: &Connection,
        keys: &Keys,
        key: &str,
        project: Option<&str>,
        capability: Capability,
    ) -> Result<Self> {
        match project_authority(db, keys, key, project)? {
            ProjectAuthority::Member(actor) => Ok(Self { actor, grant: None }),
            ProjectAuthority::Integration(grant)
                if grant.grant.capabilities.contains(&capability.manage()) =>
            {
                let name = integration_keys::actor_name(db, grant.principal.integration)?;
                Ok(Self {
                    actor: format!("external:{name}"),
                    grant: Some(grant),
                })
            }
            ProjectAuthority::Integration(_) => Err(Error::Unauthorized),
        }
    }

    pub(super) fn actor(&self) -> &str {
        &self.actor
    }
    pub(super) fn integration(&self) -> bool {
        self.grant.is_some()
    }
    pub(super) fn record(&self, tx: &Transaction<'_>, sequence: i64) -> Result<()> {
        if let Some(grant) = &self.grant {
            tx.execute(
                "INSERT INTO external_maintenance_audit(sequence,credential_id,grant_id) VALUES(?,?,?)",
                params![sequence, grant.principal.credential.to_string(), grant.grant.grant_id.to_string()],
            )?;
        }
        Ok(())
    }
    pub(super) fn record_journal(
        &self,
        tx: &Transaction<'_>,
        before: i64,
        sequence: i64,
    ) -> Result<()> {
        let Some(grant) = &self.grant else {
            return Ok(());
        };
        if sequence > before {
            return self.record(tx, sequence);
        }
        // A rotation preserves the grant and retry identity. A replacement
        // grant does not revive a receipt from an earlier authority lifetime.
        let same_grant = sequence > grant.replay_floor && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM external_maintenance_audit WHERE sequence=? AND grant_id=?)",
            params![sequence, grant.grant.grant_id.to_string()], |row| row.get::<_, bool>(0),
        )?;
        if !same_grant {
            return Err(Error::Conflict(
                "journal request predates the current project grant",
            ));
        }
        Ok(())
    }
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let valid: bool = db.query_row(
        "SELECT NOT EXISTS (
           SELECT 1 FROM external_maintenance_audit m
           JOIN activity a ON a.sequence=m.sequence
           JOIN external_project_grants g ON g.grant_id=m.grant_id
           JOIN integration_key k ON k.id=g.integration_id
           JOIN integration_key_history key ON key.credential_id=m.credential_id
           LEFT JOIN context_item_versions c ON c.activity_sequence=a.sequence
           LEFT JOIN context_item_versions prev ON (prev.item_id,prev.revision)=(c.item_id,c.revision-1)
           LEFT JOIN journal_versions j ON j.activity_sequence=a.sequence
           LEFT JOIN activity created ON created.project_id=coalesce(c.project_id,j.project_id)
              AND created.project_default_workflow_revision=1 AND created.kind='project_created'
           WHERE a.actor IS NOT ('external:'||k.actor)
              OR key.integration_id IS NOT g.integration_id
              OR m.credential_id IS NOT (
                 SELECT history.credential_id FROM integration_key_history history
                 WHERE history.integration_id=g.integration_id AND history.sequence<a.sequence
                 ORDER BY history.generation DESC LIMIT 1)
              OR g.sequence>=a.sequence OR created.sequence IS NULL OR created.sequence>=a.sequence
              OR EXISTS (
                 SELECT 1 FROM external_project_grants successor
                 WHERE successor.integration_id=g.integration_id AND successor.generation=g.generation+1
                    AND successor.sequence<=a.sequence)
              OR (g.scope='all' OR (g.scope='selected' AND EXISTS(
                 SELECT 1 FROM external_project_grant_members p
                 WHERE p.grant_id=g.grant_id AND p.project_id=created.project_id))) IS NOT TRUE
              OR (CASE a.kind
                   WHEN 'journal_updated' THEN g.edit_journal AND j.project_id IS NOT NULL
                   WHEN 'context_item_updated' THEN g.edit_context AND c.project_id IS NOT NULL
                        AND (c.revision=1 OR prev.project_id IS c.project_id)
                   WHEN 'context_item_deleted' THEN g.edit_context AND c.project_id IS NOT NULL
                        AND prev.project_id IS c.project_id
                   ELSE FALSE END) IS NOT TRUE
         ) AND NOT EXISTS (
           SELECT 1 FROM activity a LEFT JOIN external_maintenance_audit m USING(sequence)
           WHERE a.kind IN ('journal_updated','context_item_updated','context_item_deleted')
             AND a.actor GLOB 'external:*' AND m.sequence IS NULL
         )",
        [], |row| row.get(0),
    )?;
    anyhow::ensure!(valid, "invalid integration context or journal write audit");
    Ok(())
}
