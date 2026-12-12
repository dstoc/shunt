//! Recheck a routed artifact upload before any bytes are committed.

use super::super::{
    Error, Keys, Result, Store, agents, event, external_project_grants, integration_keys,
    preserve_route_version, restore, transitions,
};
use crate::integration_grant::Capability;
use rusqlite::{Transaction, params};
use std::borrow::Cow;
use uuid::Uuid;

#[derive(Eq, PartialEq)]
pub(crate) struct AttachmentAuthority {
    issue: Uuid,
    project: String,
    name: String,
    principal: integration_keys::Principal,
    grant: Uuid,
    route: Uuid,
    folder_allowed: bool,
}

impl AttachmentAuthority {
    pub(in crate::store) fn issue(&self) -> String {
        self.issue.to_string()
    }

    pub(crate) fn require_folder(&self) -> Result<()> {
        self.folder_allowed.then_some(()).ok_or(Error::Unauthorized)
    }

    fn authorize(
        tx: &Transaction<'_>,
        keys: &Keys,
        key: &str,
        project: &str,
        reference: &str,
    ) -> Result<Self> {
        let principal =
            integration_keys::authorize(tx, keys, integration_keys::Proof::Bearer(key))?;
        let grant = external_project_grants::project_grant_for(tx, principal, project)?
            .ok_or(Error::Unauthorized)?
            .grant;
        let folder_allowed = grant.capabilities.contains(&Capability::AttachArtifacts);
        let grant = grant.grant_id;
        restore::allow_work(tx)?;
        let name = integration_keys::actor_name(tx, principal.integration)?;
        let (issue, route) =
            transitions::require_routed_issue(tx, project, reference, &name, grant)?;
        Ok(Self {
            issue,
            project: project.into(),
            name,
            principal,
            grant,
            route,
            folder_allowed,
        })
    }
}

impl Store {
    pub(crate) fn preflight_integration_attachment(
        &self,
        key: &str,
        project: &str,
        reference: &str,
    ) -> Result<AttachmentAuthority> {
        let tx = self.db.unchecked_transaction()?;
        AttachmentAuthority::authorize(&tx, &self.keys, key, project, reference)
    }

    pub(in crate::store) fn with_integration_attachment<T>(
        &mut self,
        key: &str,
        preflight: AttachmentAuthority,
        publish: impl FnOnce(&Transaction<'_>, &AttachmentAuthority) -> Result<T>,
    ) -> Result<T> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = AttachmentAuthority::authorize(
            &tx,
            &self.keys,
            key,
            &preflight.project,
            &preflight.issue.to_string(),
        )?;
        if current != preflight {
            return Err(Error::Unauthorized);
        }
        let result = publish(&tx, &current)?;
        tx.commit()?;
        Ok(result)
    }
}

#[derive(Clone, Copy)]
pub(in crate::store) enum Publisher<'a> {
    Member(&'a str),
    Run(&'a str, &'a str),
    Integration(&'a AttachmentAuthority),
}

impl Publisher<'_> {
    pub(in crate::store) fn matches_receipt(
        self,
        tx: &Transaction<'_>,
        issue: &str,
        base_version: i64,
        sequence: i64,
    ) -> Result<bool> {
        let (actor, run, claim, integration) = match self {
            Self::Member(member) => (Cow::Borrowed(member), None, None, None),
            Self::Run(run, claim) => (Cow::Borrowed(run), Some(run), Some(claim), None),
            Self::Integration(authority) => (
                Cow::Owned(format!("external:{}", authority.name)),
                None,
                None,
                Some(authority.principal.integration.to_string()),
            ),
        };
        // Rotation preserves the writer. A restored incarnation may not
        // recover a receipt from before the restore.
        Ok(tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM activity a WHERE a.sequence=?1 AND a.kind='artifact_published'
                AND a.issue_id=?2 AND a.issue_version=?3+1
                AND a.actor=?4 AND a.run_id IS ?5 AND a.claim_id IS ?6
                AND ((?7 IS NULL AND a.external_credential_id IS NULL) OR EXISTS(
                    SELECT 1 FROM integration_key_history h
                    WHERE h.credential_id=a.external_credential_id AND h.integration_id=?7
                      AND NOT EXISTS(
                          SELECT 1 FROM integration_key_history reset
                          JOIN activity marking ON marking.sequence=reset.sequence
                          WHERE reset.integration_id=h.integration_id AND reset.sequence>a.sequence
                            AND marking.kind='integration_key_restored_inactive'))))",
            params![
                sequence,
                issue,
                base_version,
                actor.as_ref(),
                run,
                claim,
                integration
            ],
            |row| row.get(0),
        )?)
    }

    pub(in crate::store) fn record(
        self,
        tx: &Transaction<'_>,
        issue: &str,
        issue_version: i64,
    ) -> Result<i64> {
        if matches!(self, Self::Integration(_)) {
            // Evidence changes gates, not the routing input or the state visit.
            preserve_route_version(tx, issue, issue_version)?;
        }
        tx.execute(
            "UPDATE issues SET version=? WHERE id=?",
            params![issue_version, issue],
        )?;
        match self {
            Self::Member(member) => event(tx, "artifact_published", member, issue, None)?,
            Self::Run(_, claim) => agents::claim_event(tx, "artifact_published", claim)?,
            Self::Integration(authority) => {
                tx.execute(
                    "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,
                                          external_credential_id,route_actor,route_project_id,route_grant_id)
                     SELECT 'artifact_published','external:'||?2,id,workflow_state,version,?3,?2,?4,?5
                     FROM issues WHERE id=?1",
                    params![
                        issue,
                        authority.name,
                        authority.principal.credential.to_string(),
                        authority.project,
                        authority.grant.to_string(),
                    ],
                )?;
            }
        }
        Ok(tx.last_insert_rowid())
    }
}
