//! Instance configuration authority and durable attribution for delegated writes.

use super::*;
use crate::{api_key::Kind, integration_grant::Capability};
use integration_keys::{Principal, Proof};

#[derive(Clone, Copy)]
pub(super) enum Permission {
    ReadWorkflows,
    ManageWorkflows,
    ManageRouting,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Authorization {
    actor: String,
    integration: Option<(Principal, Uuid)>,
}

impl Authorization {
    pub(super) fn check(
        db: &Connection,
        keys: &Keys,
        key: &str,
        permission: Permission,
    ) -> Result<Self> {
        if Kind::of(key) != Some(Kind::Integration) {
            let actor = match permission {
                Permission::ManageRouting => {
                    execution_access::require_owner(db, keys, key)?;
                    "user".to_owned()
                }
                _ => execution_access::direct_principal(db, keys, key)?
                    .id()
                    .to_owned(),
            };
            return Ok(Self {
                actor,
                integration: None,
            });
        }
        let principal = integration_keys::authorize(db, keys, Proof::Bearer(key))?;
        let grant = external_project_grants::latest_grant(db, principal.integration)?
            .filter(|grant| grant.scope != external_project_grants::GrantScope::Revoked)
            .ok_or(Error::Unauthorized)?;
        let has = |p| grant.capabilities.contains(&p);
        let allowed = match permission {
            Permission::ReadWorkflows => {
                has(Capability::ReadWorkflows) || has(Capability::ManageWorkflows)
            }
            Permission::ManageWorkflows => has(Capability::ManageWorkflows),
            Permission::ManageRouting => has(Capability::ManageRoutingPolicy),
        };
        if !allowed {
            return Err(Error::Unauthorized);
        }
        let name = integration_keys::actor_name(db, principal.integration)?;
        Ok(Self {
            actor: format!("external:{name}"),
            integration: Some((principal, grant.grant_id)),
        })
    }

    pub(super) fn actor(&self) -> &str {
        &self.actor
    }

    pub(super) fn delegated(&self) -> bool {
        self.integration.is_some()
    }

    pub(super) fn record(
        &self,
        tx: &Transaction<'_>,
        sequence: i64,
        policy_revision: Option<i64>,
    ) -> Result<()> {
        if let Some((principal, grant_id)) = self.integration {
            tx.execute(
                "INSERT INTO external_instance_config_audit(sequence,credential_id,grant_id,policy_revision)
                 VALUES(?,?,?,?)",
                params![sequence, principal.credential.to_string(), grant_id.to_string(), policy_revision],
            )?;
        }
        Ok(())
    }
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let valid: bool = db.query_row(
        "WITH policy_history AS (
            SELECT policy_revision,
                lag(policy_revision) OVER (ORDER BY sequence) AS previous_revision
            FROM external_instance_config_audit WHERE policy_revision IS NOT NULL
         )
         SELECT NOT EXISTS (
           SELECT 1 FROM policy_history WHERE policy_revision<=previous_revision
         ) AND NOT EXISTS (
           SELECT 1 FROM external_instance_config_audit m
           LEFT JOIN activity a USING(sequence)
           LEFT JOIN external_project_grants g USING(grant_id)
           LEFT JOIN integration_key k ON k.id=g.integration_id
           WHERE a.sequence IS NULL OR g.grant_id IS NULL OR k.id IS NULL
              OR a.actor IS NOT ('external:'||k.actor)
              OR g.sequence>=a.sequence OR g.scope='revoked'
              OR m.credential_id IS NOT (
                 SELECT h.credential_id FROM integration_key_history h
                 WHERE h.integration_id=g.integration_id AND h.sequence<a.sequence
                 ORDER BY h.generation DESC LIMIT 1)
              OR EXISTS (
                 SELECT 1 FROM external_project_grants newer
                 WHERE newer.integration_id=g.integration_id AND newer.generation=g.generation+1
                   AND newer.sequence<=a.sequence)
              OR (CASE a.kind
                    WHEN 'workflow_definition_published' THEN g.manage_workflows AND m.policy_revision IS NULL
                    WHEN 'workflow_definition_retired' THEN g.manage_workflows AND m.policy_revision IS NULL
                    WHEN 'routing_policy_replaced' THEN
                        g.manage_routing_policy AND m.policy_revision>1 AND m.policy_revision<= (
                            SELECT revision FROM routing_policy WHERE singleton=1)
                    ELSE FALSE
                  END) IS NOT TRUE
         ) AND NOT EXISTS (
           SELECT 1 FROM activity a LEFT JOIN external_instance_config_audit m USING(sequence)
           WHERE (a.kind='routing_policy_replaced' OR (
                     a.kind IN ('workflow_definition_published','workflow_definition_retired')
                     AND a.actor GLOB 'external:*'))
             AND m.sequence IS NULL
         )",
        [], |row| row.get(0),
    )?;
    anyhow::ensure!(valid, "invalid integration instance configuration audit");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integration_grant::{Capabilities, DesiredGrant};
    use crate::integration_key::{Change, Mutation, Operation};
    use shunt::protocol::ReplacePolicy;

    #[test]
    fn instance_routing_commit_rechecks_exact_grant_and_bearer() -> anyhow::Result<()> {
        const OWNER: &str = "test-user";
        const INTEGRATION: &str = "config-test";
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let Mutation::Provisioned(provisioned) = store.change_integration_key(
            OWNER,
            INTEGRATION,
            Change {
                expected: None,
                operation: Operation::Register,
            },
        )?
        else {
            anyhow::bail!("registration did not return the new credential")
        };
        let original_key = provisioned.bearer;
        let set = |store: &mut Store, grant| {
            let version = store.external_project_grant(OWNER, INTEGRATION)?.version;
            store.set_external_project_grant(OWNER, INTEGRATION, version, grant)
        };
        let capability = |capabilities: Capabilities| DesiredGrant::NoProjects { capabilities };
        let routing = || capability(Capabilities::from([Capability::ManageRoutingPolicy]));
        set(&mut store, routing())?;
        let (policy, revocation_observation) = store.observe_routing_policy(&original_key)?;
        let edit = || ReplacePolicy {
            base_revision: policy.revision,
            source: "package shunt.routing\ndestination := {\"kind\":\"any_user\"}".into(),
        };

        set(&mut store, DesiredGrant::Revoked {})?;
        assert!(matches!(
            store.install_validated_destination(&original_key, edit(), revocation_observation),
            Err(Error::Unauthorized)
        ));
        set(&mut store, routing())?;
        let (_, old_grant) = store.observe_routing_policy(&original_key)?;
        set(
            &mut store,
            capability(Capabilities::from([
                Capability::ManageRoutingPolicy,
                Capability::ReadWorkflows,
            ])),
        )?;
        assert!(matches!(
            store.install_validated_destination(&original_key, edit(), old_grant),
            Err(Error::Unauthorized)
        ));
        let (_, old_key) = store.observe_routing_policy(&original_key)?;
        let expected = store.integration_key(OWNER, INTEGRATION)?.version;
        let Mutation::Provisioned(rotated) = store.change_integration_key(
            OWNER,
            INTEGRATION,
            Change {
                expected: Some(expected),
                operation: Operation::Rotate,
            },
        )?
        else {
            anyhow::bail!("rotation did not return the new credential")
        };
        assert!(matches!(
            store.install_validated_destination(&original_key, edit(), old_key),
            Err(Error::Unauthorized)
        ));
        let new_key = rotated.bearer;
        assert_eq!(store.destination_policy(OWNER)?, policy);
        assert_eq!(store.destination_policy(&new_key)?, policy);
        let (_, observed) = store.observe_routing_policy(&new_key)?;
        let saved = store.install_validated_destination(&new_key, edit(), observed)?;
        assert_eq!(saved.revision, policy.revision + 1);
        // Owner edits need not produce delegated audit rows. A gap in the
        // delegated revisions is valid, but their sequence must stay ordered.
        let owner = store.install_destination(
            OWNER,
            ReplacePolicy {
                base_revision: saved.revision,
                source: saved.source.clone(),
            },
        )?;
        let (_, observed) = store.observe_routing_policy(&new_key)?;
        let latest = store.install_validated_destination(
            &new_key,
            ReplacePolicy {
                base_revision: owner.revision,
                source: owner.source,
            },
            observed,
        )?;
        assert_eq!(latest.revision, saved.revision + 2);
        verify(&store.db)?;

        // Startup must reject an orphan witness even when foreign-key
        // enforcement was disabled when the database was written.
        store.db.pragma_update(None, "foreign_keys", false)?;
        {
            let tx = store.db.transaction()?;
            assert_eq!(
                tx.execute(
                    "UPDATE external_instance_config_audit SET grant_id=? WHERE policy_revision=?",
                    params![Uuid::new_v4().to_string(), saved.revision],
                )?,
                1
            );
            assert!(
                verify(&tx)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid integration instance configuration audit")
            );
        }
        store.db.pragma_update(None, "foreign_keys", true)?;
        verify(&store.db)?;

        {
            let tx = store.db.transaction()?;
            tx.execute(
                "UPDATE external_instance_config_audit SET policy_revision=NULL WHERE policy_revision=?",
                [saved.revision],
            )?;
            tx.execute(
                "UPDATE external_instance_config_audit SET policy_revision=? WHERE policy_revision=?",
                params![saved.revision, latest.revision],
            )?;
            tx.execute(
                "UPDATE external_instance_config_audit SET policy_revision=? WHERE policy_revision IS NULL",
                [latest.revision],
            )?;
            assert!(
                verify(&tx)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid integration instance configuration audit")
            );
        }
        let tx = store.db.transaction()?;
        assert_eq!(
            tx.execute(
                "DELETE FROM external_instance_config_audit WHERE policy_revision=?",
                [saved.revision],
            )?,
            1
        );
        assert!(
            verify(&tx)
                .unwrap_err()
                .to_string()
                .contains("invalid integration instance configuration audit")
        );
        Ok(())
    }
}
