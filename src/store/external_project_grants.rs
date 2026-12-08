//! Durable qualified grants for independently named integrations.
//!
//! A grant is bound to the principal, not its current bearer incarnation.

use super::*;
use crate::integration_grant::{
    Capabilities, Capability, DesiredGrant, GrantVersion, GrantView, MAX_PROJECTS, Scope,
};
use std::collections::BTreeSet;

#[cfg(test)]
use integration_keys::ACTOR as ACTOR_NAME;
use integration_keys::{Principal, Proof};
const GRANTED: &str = "external_project_granted";
const REVOKED: &str = "external_project_revoked";

#[cfg(test)]
pub(crate) enum GrantRequest<'a> {
    Selected(&'a [String]),
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrantScope {
    NoProjects,
    Selected,
    All,
    Revoked,
}

impl GrantScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::NoProjects => "no_projects",
            Self::Selected => "selected",
            Self::All => "all",
            Self::Revoked => "revoked",
        }
    }

    fn active(self) -> bool {
        self != Self::Revoked
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GrantObservation {
    pub generation: i64,
    /// Identifies this generation even if restore reuses its number and sequence.
    pub grant_id: Uuid,
    pub key_audit_id: Uuid,
    pub sequence: i64,
    pub scope: GrantScope,
    pub capabilities: Capabilities,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ProjectGrant {
    pub grant: GrantObservation,
    pub(crate) principal: Principal,
    /// Exclusive lower bound for replay using this generation and project.
    pub replay_floor: i64,
}

fn parse_grant_id(value: &str) -> Result<Uuid> {
    let id = parse_id(value)?;
    if id.get_version_num() != 4
        || id.get_variant() != uuid::Variant::RFC4122
        || id.to_string() != value
    {
        return Err(Error::InvalidActivity);
    }
    Ok(id)
}

pub(super) fn latest_grant(db: &Connection, integration: Uuid) -> Result<Option<GrantObservation>> {
    let row = db
        .query_row(
            "SELECT generation,grant_id,key_audit_id,sequence,scope,direct_move,create_issue,review_proposals,edit_context,edit_journal,read_projects,read_issues,read_artifacts,edit_issue,edit_labels,read_workflows,manage_workflows,manage_routing_policy,read_context,read_journals,read_shared_context,edit_issue_relations,park_issue,attach_artifacts,read_runs,read_usage,read_activity
             FROM external_project_grants WHERE integration_id=? ORDER BY generation DESC LIMIT 1",
            [integration.to_string()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, bool>(5)?,
                    r.get::<_, bool>(6)?,
                    r.get::<_, bool>(7)?,
                    r.get::<_, bool>(8)?,
                    r.get::<_, bool>(9)?,
                    r.get::<_, bool>(10)?,
                    r.get::<_, bool>(11)?,
                    r.get::<_, bool>(12)?,
                    r.get::<_, bool>(13)?,
                    r.get::<_, bool>(14)?,
                    r.get::<_, bool>(15)?,
                    r.get::<_, bool>(16)?,
                    r.get::<_, bool>(17)?,
                    r.get::<_, bool>(18)?,
                    r.get::<_, bool>(19)?,
                    r.get::<_, bool>(20)?,
                    r.get::<_, bool>(21)?,
                    r.get::<_, bool>(22)?,
                    r.get::<_, bool>(23)?,
                    r.get::<_, bool>(24)?,
                    r.get::<_, bool>(25)?,
                    r.get::<_, bool>(26)?,
                ))
            },
        )
        .optional()?;
    row.map(
        |(
            generation,
            grant_id,
            key_audit_id,
            sequence,
            scope,
            direct_move,
            create_issue,
            review_proposals,
            edit_context,
            edit_journal,
            read_projects,
            read_issues,
            read_artifacts,
            edit_issue,
            edit_labels,
            read_workflows,
            manage_workflows,
            manage_routing_policy,
            read_context,
            read_journals,
            read_shared_context,
            edit_issue_relations,
            park_issue,
            attach_artifacts,
            read_runs,
            read_usage,
            read_activity,
        )| {
            let scope = match scope.as_str() {
                "no_projects" => GrantScope::NoProjects,
                "selected" => GrantScope::Selected,
                "all" => GrantScope::All,
                "revoked" => GrantScope::Revoked,
                _ => return Err(Error::InvalidActivity),
            };
            Ok(GrantObservation {
                generation,
                grant_id: parse_grant_id(&grant_id)?,
                key_audit_id: parse_id(&key_audit_id)?,
                sequence,
                scope,
                capabilities: [
                    (direct_move, Capability::DirectMove),
                    (create_issue, Capability::CreateIssue),
                    (review_proposals, Capability::ReviewProposals),
                    (edit_context, Capability::ManageContext),
                    (edit_journal, Capability::ManageJournals),
                    (read_projects, Capability::ReadProjects),
                    (read_issues, Capability::ReadIssues),
                    (read_artifacts, Capability::ReadArtifacts),
                    (edit_issue, Capability::EditIssue),
                    (edit_labels, Capability::EditLabels),
                    (read_workflows, Capability::ReadWorkflows),
                    (manage_workflows, Capability::ManageWorkflows),
                    (manage_routing_policy, Capability::ManageRoutingPolicy),
                    (read_context, Capability::ReadContext),
                    (read_journals, Capability::ReadJournals),
                    (read_shared_context, Capability::ReadSharedContext),
                    (edit_issue_relations, Capability::EditIssueRelations),
                    (park_issue, Capability::ParkIssue),
                    (attach_artifacts, Capability::AttachArtifacts),
                    (read_runs, Capability::ReadRuns),
                    (read_usage, Capability::ReadUsage),
                    (read_activity, Capability::ReadActivity),
                ]
                .into_iter()
                .filter_map(|(enabled, capability)| enabled.then_some(capability))
                .collect(),
            })
        },
    )
    .transpose()
}

fn write(
    tx: &Transaction<'_>,
    previous: i64,
    audit_id: Uuid,
    scope: GrantScope,
    projects: &BTreeSet<&str>,
    capabilities: Capabilities,
    actor: &str,
) -> Result<GrantObservation> {
    let generation = previous.checked_add(1).ok_or(Error::Conflict(
        "external project grant generation exhausted",
    ))?;
    let grant_id = Uuid::new_v4();
    let kind = if scope.active() { GRANTED } else { REVOKED };
    let sequence = activity::record_instance_event(tx, kind, actor)?;
    tx.execute(
        "INSERT INTO external_project_grants(integration_id,generation,grant_id,sequence,key_audit_id,scope,direct_move,create_issue,review_proposals,edit_context,edit_journal,read_projects,read_issues,read_artifacts,edit_issue,edit_labels,read_workflows,manage_workflows,manage_routing_policy, read_context,read_journals,read_shared_context,edit_issue_relations,park_issue,attach_artifacts,read_runs,read_usage,read_activity) VALUES(?1,?2,?3,?4,?1,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27)",
        params![audit_id.to_string(), generation, grant_id.to_string(), sequence, scope.as_str(), capabilities.contains(&Capability::DirectMove), capabilities.contains(&Capability::CreateIssue), capabilities.contains(&Capability::ReviewProposals), capabilities.contains(&Capability::ManageContext), capabilities.contains(&Capability::ManageJournals), capabilities.contains(&Capability::ReadProjects), capabilities.contains(&Capability::ReadIssues), capabilities.contains(&Capability::ReadArtifacts), capabilities.contains(&Capability::EditIssue), capabilities.contains(&Capability::EditLabels), capabilities.contains(&Capability::ReadWorkflows), capabilities.contains(&Capability::ManageWorkflows), capabilities.contains(&Capability::ManageRoutingPolicy), capabilities.contains(&Capability::ReadContext), capabilities.contains(&Capability::ReadJournals), capabilities.contains(&Capability::ReadSharedContext), capabilities.contains(&Capability::EditIssueRelations), capabilities.contains(&Capability::ParkIssue), capabilities.contains(&Capability::AttachArtifacts), capabilities.contains(&Capability::ReadRuns), capabilities.contains(&Capability::ReadUsage), capabilities.contains(&Capability::ReadActivity)],
    )?;
    for project in projects {
        tx.execute(
            "INSERT INTO external_project_grant_members(grant_id,project_id) VALUES(?,?)",
            params![grant_id.to_string(), project],
        )?;
    }
    Ok(GrantObservation {
        generation,
        grant_id,
        key_audit_id: audit_id,
        sequence,
        scope,
        capabilities,
    })
}

// Credential revocation and offline restore pass no active principal and
// retire the grant in the same transaction as credential invalidation.
pub(crate) fn retire(tx: &Transaction<'_>, integration: Uuid, author: &str) -> Result<()> {
    if let Some(grant) = latest_grant(tx, integration)?
        && grant.scope.active()
    {
        write(
            tx,
            grant.generation,
            grant.key_audit_id,
            GrantScope::Revoked,
            &BTreeSet::new(),
            Capabilities::default(),
            author,
        )?;
    }
    Ok(())
}

fn version(binding: Uuid, grant: Option<&GrantObservation>) -> GrantVersion {
    GrantVersion {
        binding,
        generation: grant.map_or(0, |grant| grant.generation),
        grant_id: grant.map(|grant| grant.grant_id),
    }
}

fn view(db: &Connection, binding: Uuid, grant: Option<&GrantObservation>) -> Result<GrantView> {
    let version = version(binding, grant);
    let Some(grant) = grant else {
        return Ok(GrantView {
            version,
            scope: Scope::None,
            project_ids: Vec::new(),
            capabilities: Capabilities::new(),
        });
    };
    let (scope, project_ids) = match grant.scope {
        GrantScope::Selected => {
            let mut query = db.prepare(
                "SELECT project_id FROM external_project_grant_members WHERE grant_id=? ORDER BY project_id",
            )?;
            let ids = query
                .query_map([grant.grant_id.to_string()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;
            (Scope::Selected, ids)
        }
        GrantScope::NoProjects => (Scope::NoProjects, Vec::new()),
        GrantScope::All => (Scope::All, Vec::new()),
        GrantScope::Revoked => (Scope::Revoked, Vec::new()),
    };
    Ok(GrantView {
        version,
        scope,
        project_ids,
        capabilities: grant.capabilities.clone(),
    })
}

impl Store {
    #[cfg(test)]
    pub(crate) fn fixture_grant_default_actor(&mut self, owner: &str) -> Result<()> {
        let revision = self
            .external_project_grant(owner, integration_keys::ACTOR)?
            .version
            .generation;
        self.fixture_set_external_project_grant(
            owner,
            revision,
            GrantRequest::Selected(&[agent_work::PROJECT.to_owned()]),
        )?;
        Ok(())
    }

    pub(crate) fn external_project_grant(&self, user: &str, actor: &str) -> Result<GrantView> {
        self.owner_issue_project(user, None)?;
        let tx = self.db.unchecked_transaction()?;
        let integration = integration_keys::integration_id(&tx, actor)?;
        let binding = integration_keys::grant_binding(&tx, integration)?;
        let current = latest_grant(&tx, integration)?;
        view(&tx, binding, current.as_ref())
    }

    pub(crate) fn set_external_project_grant(
        &mut self,
        user: &str,
        actor: &str,
        expected: GrantVersion,
        request: DesiredGrant,
    ) -> Result<GrantView> {
        self.owner_issue_project(user, None)?;
        let (scope, projects, capabilities) = match request {
            DesiredGrant::NoProjects { capabilities } => {
                (GrantScope::NoProjects, Vec::new(), capabilities)
            }
            DesiredGrant::All { capabilities } => (GrantScope::All, Vec::new(), capabilities),
            DesiredGrant::Revoked {} => (GrantScope::Revoked, Vec::new(), Capabilities::new()),
            DesiredGrant::Selected {
                project_ids,
                capabilities,
            } => {
                if project_ids.is_empty() {
                    return Err(Error::Invalid("selected grant needs at least one project"));
                }
                (GrantScope::Selected, project_ids, capabilities)
            }
        };
        if projects.len() > MAX_PROJECTS {
            return Err(Error::Invalid("too many explicit project IDs"));
        }
        let selected = projects.iter().map(String::as_str).collect::<BTreeSet<_>>();
        if selected.len() != projects.len() {
            return Err(Error::Invalid("duplicate project ID"));
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        restore::allow_work(&tx)?;
        let integration = integration_keys::integration_id(&tx, actor)?;
        let binding = integration_keys::grant_binding(&tx, integration)?;
        let current = latest_grant(&tx, integration)?;
        let version = version(binding, current.as_ref());
        if expected != version {
            return Err(Error::Conflict("stale external project grant version"));
        }
        let audit_id = if scope == GrantScope::Revoked {
            let Some(grant) = current.as_ref().filter(|grant| grant.scope.active()) else {
                return view(&tx, binding, current.as_ref());
            };
            grant.key_audit_id
        } else {
            for project in &selected {
                shunt::context::validate_id(project, "invalid project ID")
                    .map_err(Error::Invalid)?;
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?)",
                    [project],
                    |r| r.get(0),
                )?;
                if !exists {
                    return Err(Error::Missing);
                }
            }
            let audit_id = integration_keys::active(&tx, actor)?
                .map(|principal| principal.integration)
                .ok_or(Error::Conflict("no external credential configured"))?;
            if let Some(grant) = current.as_ref()
                && grant.scope == scope
                && grant.key_audit_id == audit_id
                && grant.capabilities == capabilities
            {
                let current_view = view(&tx, binding, Some(grant))?;
                if current_view
                    .project_ids
                    .iter()
                    .map(String::as_str)
                    .eq(selected.iter().copied())
                {
                    return Ok(current_view);
                }
            }
            audit_id
        };
        let grant = write(
            &tx,
            version.generation,
            audit_id,
            scope,
            &selected,
            capabilities,
            "user",
        )?;
        let updated = view(&tx, binding, Some(&grant))?;
        tx.commit()?;
        Ok(updated)
    }

    #[cfg(test)]
    pub(crate) fn fixture_set_external_project_grant(
        &mut self,
        user: &str,
        expected_generation: i64,
        request: GrantRequest<'_>,
    ) -> Result<Option<GrantObservation>> {
        let integration = integration_keys::integration_id(&self.db, ACTOR_NAME)?;
        let expected = GrantVersion {
            generation: expected_generation,
            ..self.external_project_grant(user, ACTOR_NAME)?.version
        };
        let request = match request {
            GrantRequest::All => DesiredGrant::All {
                capabilities: Capabilities::new(),
            },
            GrantRequest::Selected([]) => DesiredGrant::Revoked {},
            GrantRequest::Selected(projects) => DesiredGrant::Selected {
                capabilities: Capabilities::new(),
                project_ids: projects.to_vec(),
            },
        };
        let revoke = matches!(request, DesiredGrant::Revoked {});
        let result = self.set_external_project_grant(user, ACTOR_NAME, expected, request)?;
        if revoke && result.version == expected {
            return Ok(None);
        }
        latest_grant(&self.db, integration)
    }
}

// Pass the mutation transaction for a commit-time authority check. This
// establishes only project authority. Route and workflow checks are separate.
#[allow(dead_code)]
pub(crate) fn explicit_grant(
    db: &Connection,
    keys: &Keys,
    key: &str,
    actor: &str,
    project: &str,
) -> Result<Option<ProjectGrant>> {
    let principal = integration_keys::authorize(db, keys, Proof::Bearer(key))?;
    if integration_keys::actor_name(db, principal.integration)? != actor {
        return Err(Error::Unauthorized);
    }
    project_grant_for(db, principal, project)
}

pub(super) fn project_grant_for(
    db: &Connection,
    principal: Principal,
    project: &str,
) -> Result<Option<ProjectGrant>> {
    integration_keys::assert_current(db, principal)?;
    let Some(grant) = latest_grant(db, principal.integration)?.filter(|grant| grant.scope.active())
    else {
        return Ok(None);
    };
    let creation: Option<i64> = db
        .query_row(
            "SELECT a.sequence FROM projects p JOIN activity a ON a.project_id=p.id
             WHERE p.id=?1 AND a.project_default_workflow_revision=1 AND a.kind='project_created'
               AND (?2 OR EXISTS(
                  SELECT 1 FROM external_project_grant_members WHERE grant_id=?3 AND project_id=p.id
               ))",
            params![
                project,
                grant.scope == GrantScope::All,
                grant.grant_id.to_string()
            ],
            |r| r.get(0),
        )
        .optional()?;
    Ok(creation.map(|sequence| ProjectGrant {
        replay_floor: grant.sequence.max(sequence),
        grant,
        principal,
    }))
}

/// An active grant observed in the same transaction as the read. This does
/// not check or confer a route, and cannot authorize a write.
pub(super) fn read_grant(
    tx: &Transaction<'_>,
    keys: &Keys,
    key: &str,
    capability: Capability,
) -> Result<GrantObservation> {
    let principal = integration_keys::authorize(tx, keys, Proof::Bearer(key))?;
    latest_grant(tx, principal.integration)?
        .filter(|grant| grant.scope.active() && grant.capabilities.contains(&capability))
        .ok_or(Error::Unauthorized)
}

impl GrantObservation {
    pub(super) fn allows_project(&self, tx: &Transaction<'_>, project: &str) -> Result<bool> {
        Ok(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM projects p WHERE p.id=?1 AND
             (?2 OR EXISTS(SELECT 1 FROM external_project_grant_members
                       WHERE grant_id=?3 AND project_id=p.id)))",
            params![
                project,
                self.scope == GrantScope::All,
                self.grant_id.to_string()
            ],
            |r| r.get(0),
        )?)
    }
}

pub(super) fn read_project_grant(
    tx: &Transaction<'_>,
    keys: &Keys,
    key: &str,
    project: &str,
    capability: Capability,
) -> Result<GrantObservation> {
    let grant = read_grant(tx, keys, key, capability)?;
    if !grant.allows_project(tx, project)? {
        return Err(Error::Unauthorized);
    }
    Ok(grant)
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let held = restore::identity(db)?.is_some();
    let active_without_credential: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM external_project_grants g
            JOIN integration_key k ON k.id=g.integration_id
            WHERE g.scope<>'revoked' AND (?1 OR k.credential_id IS NULL)
            AND NOT EXISTS(SELECT 1 FROM external_project_grants newer
                           WHERE newer.integration_id=g.integration_id AND newer.generation>g.generation)
         )",
        [held],
        |r| r.get(0),
    )?;
    anyhow::ensure!(
        !active_without_credential,
        "active project grant has no active integration credential"
    );
    let invalid: bool = db.query_row(
        "WITH history AS (
           SELECT g.*, a.kind, a.valid_subject,
                  row_number() OVER revisions AS ordinal,
                  lag(g.sequence) OVER revisions AS previous_sequence,
                  lag(g.key_audit_id) OVER revisions AS previous_key,
                  lag(a.kind) OVER revisions AS previous_kind
           FROM external_project_grants g LEFT JOIN activity a ON a.sequence=g.sequence
           WINDOW revisions AS (PARTITION BY g.integration_id ORDER BY g.generation)
         ), member_counts AS (
           SELECT grant_id, count(*) AS projects
           FROM external_project_grant_members GROUP BY grant_id
         )
         SELECT EXISTS(
           SELECT 1 FROM history h LEFT JOIN member_counts m USING(grant_id)
           WHERE h.integration_id<>h.key_audit_id OR generation<>ordinal OR sequence<=previous_sequence OR valid_subject IS NOT 1
             OR kind NOT IN ('external_project_granted','external_project_revoked')
             OR (kind='external_project_granted' AND (
                  NOT ((scope='selected' AND coalesce(m.projects,0) BETWEEN 1 AND ?1)
                    OR (scope IN ('all','no_projects') AND m.projects IS NULL))
                  OR (SELECT k.credential_id FROM integration_key_history k
                      WHERE k.integration_id=h.integration_id AND k.sequence<h.sequence
                      ORDER BY k.generation DESC LIMIT 1) IS NULL
                  OR (previous_kind='external_project_granted' AND previous_key<>key_audit_id)))
             OR (kind='external_project_revoked' AND (
                  scope<>'revoked' OR m.projects IS NOT NULL OR previous_kind IS NOT 'external_project_granted'
                  OR previous_key<>key_audit_id))
         ) OR EXISTS(
           SELECT 1 FROM activity a LEFT JOIN external_project_grants g USING(sequence)
           WHERE a.kind IN ('external_project_granted','external_project_revoked') AND g.generation IS NULL
         ) OR EXISTS(
           SELECT 1 FROM external_project_grant_members m
           LEFT JOIN external_project_grants g USING(grant_id)
           LEFT JOIN activity created ON created.project_id=m.project_id
             AND created.project_default_workflow_revision=1 AND created.kind='project_created'
           WHERE g.sequence IS NULL OR created.sequence IS NULL OR created.sequence>=g.sequence
         )",
        [MAX_PROJECTS],
        |r| r.get(0),
    )?;
    anyhow::ensure!(!invalid, "invalid external project grant history");
    let mut statement = db.prepare("SELECT grant_id,key_audit_id FROM external_project_grants")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let grant_id: String = row.get(0)?;
        anyhow::ensure!(
            parse_grant_id(&grant_id).is_ok() && grant_id != row.get::<_, String>(1)?,
            "invalid external project grant ID"
        );
        let id: String = row.get(1)?;
        anyhow::ensure!(
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM integration_key WHERE id=?1)",
                [&id],
                |r| r.get::<_, bool>(0)
            )?,
            "invalid external key audit ID"
        );
    }
    // A canonical policy result is deliberately independent of live grants,
    // but must still belong to the issue's project.
    let invalid_route_project: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM agent_routes r LEFT JOIN issues i ON i.id=r.issue_id
            WHERE i.id IS NULL OR r.project_id IS NOT i.project_id
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(
        !invalid_route_project,
        "invalid persisted qualified actor route"
    );
    // Historical events retain their grant after withdrawal or held restore.
    // Check the projected issue, the grant's lifetime and the project's birth.
    // Ordinary and related rows follow the last route boundary of the
    // projected issue, which may differ from the primary event's subject.
    let invalid_lineage: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM actor_route_activity r
            LEFT JOIN issues i ON i.id=r.issue_id
            LEFT JOIN activity a ON a.sequence=r.sequence
            LEFT JOIN activity_related related ON (related.issue_id,related.sequence)=(r.issue_id,r.sequence)
            LEFT JOIN external_project_grants g ON g.grant_id=r.grant_id
            LEFT JOIN integration_key k ON k.id=g.integration_id
            LEFT JOIN activity boundary ON boundary.sequence=(
                SELECT b.sequence FROM activity b
                WHERE b.issue_id=r.issue_id AND b.sequence<r.sequence
                  AND b.kind IN ('route_entered','route_exited')
                ORDER BY b.sequence DESC LIMIT 1)
            LEFT JOIN external_project_grants next ON next.integration_id=g.integration_id
              AND next.generation=g.generation+1
            LEFT JOIN activity created ON created.project_id=i.project_id
              AND created.project_default_workflow_revision=1 AND created.kind='project_created'
            WHERE i.id IS NULL OR r.project_id IS NOT i.project_id
               OR (r.related=0 AND a.issue_id IS NOT r.issue_id)
               OR (r.related=1 AND related.issue_id IS NULL)
               OR a.kind IN ('issue_runner_opted_in','issue_runner_opted_out')
               OR (CASE WHEN r.related=0 AND a.kind IN ('route_entered','route_exited')
                     THEN (a.route_actor IS '*' OR a.route_actor IS k.actor)
                     ELSE (boundary.kind IS 'route_entered'
                       AND (boundary.route_actor IS '*' OR boundary.route_actor IS k.actor))
                   END) IS NOT TRUE
               OR g.sequence IS NULL OR r.sequence<=g.sequence
               OR created.sequence IS NULL OR r.sequence<=created.sequence
               OR r.sequence>=next.sequence
               OR (SELECT v.credential_id FROM integration_key_history v
                   WHERE v.integration_id=g.integration_id AND v.sequence<r.sequence
                   ORDER BY v.generation DESC LIMIT 1) IS NULL
               OR NOT (g.scope='all' OR (g.scope='selected' AND EXISTS(
                    SELECT 1 FROM external_project_grant_members m
                    WHERE (m.grant_id,m.project_id)=(g.grant_id,r.project_id))))
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(!invalid_lineage, "invalid qualified actor activity lineage");
    // Canonical route changes encode their audience explicitly. Unlike
    // ordinary issue events, a missing route audience is reconstructible:
    // we have the actor selector and exact event-time grant/key histories.
    let missing_route_audience: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM activity a JOIN issues i ON i.id=a.issue_id
            JOIN integration_key k ON (a.route_actor='*' OR a.route_actor=k.actor)
            JOIN external_project_grants g ON g.integration_id=k.id
               AND g.generation=(SELECT max(v.generation) FROM external_project_grants v
                                 WHERE v.integration_id=k.id AND v.sequence<a.sequence)
            JOIN activity created ON created.project_id=i.project_id
              AND created.project_default_workflow_revision=1 AND created.kind='project_created'
            WHERE a.kind IN ('route_entered','route_exited') AND a.route_actor IS NOT NULL
              AND created.sequence<a.sequence
              AND (g.scope='all' OR (g.scope='selected' AND EXISTS(
                    SELECT 1 FROM external_project_grant_members m
                    WHERE (m.grant_id,m.project_id)=(g.grant_id,i.project_id))))
              AND (SELECT v.credential_id FROM integration_key_history v
                   WHERE v.integration_id=k.id AND v.sequence<a.sequence
                   ORDER BY v.generation DESC LIMIT 1) IS NOT NULL
              AND NOT EXISTS(SELECT 1 FROM actor_route_activity r
                  WHERE (r.sequence,r.issue_id,r.grant_id,r.project_id)
                     =(a.sequence,i.id,g.grant_id,i.project_id) AND r.related=0)
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(
        !missing_route_audience,
        "invalid qualified actor activity lineage"
    );
    // A state write withdraws the exact authorized route immediately
    // before recording its transition. The projection supplies the audience
    // for that exit; do not accept a matching row from an earlier batch.
    let invalid_action: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM activity a JOIN issues i ON i.id=a.issue_id
             LEFT JOIN activity exit ON exit.sequence=a.sequence-1
             LEFT JOIN external_project_grants g ON g.grant_id=a.route_grant_id
             LEFT JOIN integration_key k ON k.id=g.integration_id
             LEFT JOIN integration_key_history key ON key.credential_id=a.external_credential_id
             WHERE a.kind='issue_transitioned'
               AND (a.route_grant_id IS NOT NULL OR substr(a.actor,1,9)='external:')
               AND (a.actor IS NOT ('external:'||k.actor)
                    OR a.route_actor IS NOT k.actor
                    OR key.integration_id IS NOT g.integration_id
                    OR key.credential_id IS NOT (
                        SELECT active.credential_id FROM integration_key_history active
                        WHERE active.integration_id=k.id AND active.sequence<a.sequence
                        ORDER BY active.generation DESC LIMIT 1)
                    OR a.run_id IS NOT NULL OR a.claim_id IS NOT NULL
                    OR a.route_grant_id IS NULL OR a.route_project_id IS NOT i.project_id
                    OR exit.kind IS NOT 'route_exited' OR exit.actor IS NOT 'server'
                    OR exit.issue_id IS NOT a.issue_id OR exit.issue_version IS NOT a.issue_version
                    OR exit.workflow_state IS NOT a.from_state
                    OR exit.definition_revision IS NOT a.workflow_revision
                    OR NOT EXISTS(
                        SELECT 1 FROM actor_route_activity audience
                        WHERE (audience.sequence,audience.issue_id,audience.grant_id,audience.project_id)
                           IS (exit.sequence,a.issue_id,a.route_grant_id,a.route_project_id)
                          AND audience.related=0)
                    OR a.definition_revision IS NOT a.workflow_revision
                    OR (a.from_entry_version>0 AND a.from_entry_version<a.issue_version
                        AND a.issue_version<=i.version) IS NOT TRUE
                    OR NOT EXISTS (
                        SELECT 1 FROM workflow_edges e JOIN workflow_states source
                          ON (source.revision,source.id)=(e.revision,e.source)
                        WHERE (e.revision,e.source,e.action,e.destination)=
                              (a.workflow_revision,a.from_state,a.action,a.workflow_state)
                          AND (e.actors_unrestricted OR EXISTS(
                                SELECT 1 FROM workflow_edge_external_actors allowed
                                WHERE (allowed.revision,allowed.edge_id,allowed.name)=(e.revision,e.id,k.actor)))
                          AND source.kind='active'))
         )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        !invalid_action,
        "invalid qualified actor transition attribution"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "fixture-owner";
    const RUNNER: &str = "fixture-runner";
    const KEY: &str = "sk-she-fixture";
    const NEW_KEY: &str = "sk-she-replacement";

    fn open(path: &Path, key: Option<&str>) -> anyhow::Result<Store> {
        Store::open(path, Keys::new(&"ab".repeat(32), USER, RUNNER, key)?, None)
    }

    fn project(store: &mut Store, id: &str, name: &str) {
        store
            .owner_create_project(
                USER,
                crate::project_pause::CreateProject {
                    id: id.into(),
                    name: name.into(),
                    workflow_id: definitions::STARTER_WORKFLOW,
                    workflow_revision: WORKFLOW_REVISION,
                },
            )
            .unwrap();
    }

    fn set(
        store: &mut Store,
        generation: i64,
        projects: &[&str],
    ) -> Result<Option<GrantObservation>> {
        store.fixture_set_external_project_grant(
            USER,
            generation,
            GrantRequest::Selected(&projects.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()),
        )
    }

    fn read(store: &Store, key: &str, project: &str) -> Result<Option<ProjectGrant>> {
        explicit_grant(&store.db, &store.keys, key, ACTOR_NAME, project)
    }

    #[test]
    fn named_keys_and_grants_are_independent_through_rotation_and_restore() -> anyhow::Result<()> {
        use crate::integration_key::{Change, Mutation, Operation};

        let root = tempfile::tempdir()?;
        let mut store = open(&root.path().join("db"), None)?;
        project(&mut store, "ops", "Operations");
        let register = |store: &mut Store, actor| -> anyhow::Result<_> {
            let Mutation::Provisioned(key) = store.change_integration_key(
                USER,
                actor,
                Change {
                    expected: None,
                    operation: Operation::Register,
                },
            )?
            else {
                anyhow::bail!("expected a credential")
            };
            Ok(key)
        };
        let ci = register(&mut store, "ci")?;
        let qa = register(&mut store, "qa")?;
        assert_ne!(ci.view.integration_id, qa.view.integration_id);
        assert!(register(&mut store, "ci").is_err());
        assert!(store.integration_key(USER, "tracer").is_err());

        let ci_baseline = store.external_project_grant(USER, "ci")?.version;
        let qa_baseline = store.external_project_grant(USER, "qa")?.version;
        assert_eq!(ci_baseline.generation, qa_baseline.generation);
        assert_eq!(ci_baseline.grant_id, qa_baseline.grant_id);
        assert_ne!(ci_baseline.binding, qa_baseline.binding);
        assert!(matches!(
            store.set_external_project_grant(
                USER,
                "qa",
                ci_baseline,
                DesiredGrant::All {
                    capabilities: Capabilities::new(),
                }
            ),
            Err(Error::Conflict("stale external project grant version"))
        ));
        let ci_grant = store.set_external_project_grant(
            USER,
            "ci",
            ci_baseline,
            DesiredGrant::Selected {
                capabilities: Capabilities::new(),
                project_ids: vec!["ops".into()],
            },
        )?;
        let qa_grant = store.set_external_project_grant(
            USER,
            "qa",
            qa_baseline,
            DesiredGrant::All {
                capabilities: Capabilities::new(),
            },
        )?;
        assert_eq!(ci_grant.version.generation, qa_grant.version.generation);
        assert_ne!(ci_grant.version.grant_id, qa_grant.version.grant_id);
        assert!(matches!(
            store.set_external_project_grant(
                USER,
                "qa",
                ci_grant.version,
                DesiredGrant::Revoked {}
            ),
            Err(Error::Conflict(_))
        ));

        let grant = |store: &Store, bearer, actor, project| {
            explicit_grant(&store.db, &store.keys, bearer, actor, project)
        };
        assert!(grant(&store, &ci.bearer, "ci", "default")?.is_none());
        assert!(matches!(
            grant(&store, &ci.bearer, "qa", "ops"),
            Err(Error::Unauthorized)
        ));
        assert!(grant(&store, &qa.bearer, "qa", "default")?.is_some());
        let old = grant(&store, &ci.bearer, "ci", "ops")?.unwrap().principal;
        let Mutation::Provisioned(new_ci) = store.change_integration_key(
            USER,
            "ci",
            Change {
                expected: Some(ci.view.version),
                operation: Operation::Rotate,
            },
        )?
        else {
            anyhow::bail!("expected a replacement credential")
        };
        assert!(matches!(
            store.check_integration_subscription(old),
            Err(Error::Unauthorized)
        ));
        assert_eq!(
            store.external_project_grant(USER, "ci")?.version,
            ci_grant.version
        );
        assert!(grant(&store, &new_ci.bearer, "ci", "ops")?.is_some());
        assert!(grant(&store, &qa.bearer, "qa", "ops")?.is_some());

        store.change_integration_key(
            USER,
            "ci",
            Change {
                expected: Some(new_ci.view.version),
                operation: Operation::Revoke,
            },
        )?;
        assert!(matches!(
            grant(&store, &new_ci.bearer, "ci", "ops"),
            Err(Error::Unauthorized)
        ));
        assert_eq!(
            store.external_project_grant(USER, "ci")?.scope,
            Scope::Revoked
        );
        assert_eq!(
            store.external_project_grant(USER, "qa")?.version,
            qa_grant.version
        );
        integration_keys::verify(&store.db)?;
        verify(&store.db)?;

        let tx = store.db.transaction()?;
        integration_keys::retire_for_restore(&tx)?;
        assert_eq!(
            latest_grant(&tx, qa.view.integration_id)?.unwrap().scope,
            GrantScope::Revoked
        );
        assert_eq!(
            latest_grant(&tx, ci.view.integration_id)?
                .unwrap()
                .generation,
            2
        );
        integration_keys::verify(&tx)?;
        verify(&tx)?;
        tx.commit()?;
        assert!(matches!(
            grant(&store, &qa.bearer, "qa", "default"),
            Err(Error::Unauthorized)
        ));
        Ok(())
    }

    #[test]
    fn explicit_sets_are_generation_checked_and_historical() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("source");
        let mut store = open(&path, Some(KEY))?;
        project(&mut store, "ops", "Operations");
        assert!(integration_keys::authorize(&store.db, &store.keys, Proof::Bearer(KEY)).is_ok());
        assert!(read(&store, KEY, "default")?.is_none());
        assert!(matches!(
            store.fixture_set_external_project_grant(
                KEY,
                0,
                GrantRequest::Selected(&["ops".into()])
            ),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(set(&mut store, 0, &["all"]), Err(Error::Missing)));
        assert!(matches!(
            set(&mut store, 0, &["Operations"]),
            Err(Error::Invalid(_) | Error::Missing)
        ));
        assert!(matches!(
            set(&mut store, 0, &["ops", "ops"]),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            set(&mut store, 0, &["ops"; MAX_PROJECTS + 1]),
            Err(Error::Invalid(_))
        ));

        let first = set(&mut store, 0, &["ops", "default"])?.unwrap();
        assert_eq!(first.generation, 1);
        let payload = KEY.strip_prefix(crate::api_key::EXTERNAL_PREFIX).unwrap();
        assert!(matches!(
            read(&store, payload, "ops"),
            Err(Error::Unauthorized)
        ));

        assert_eq!(
            first.key_audit_id,
            store.integration_key(USER, ACTOR_NAME)?.integration_id
        );
        assert_eq!(
            set(&mut store, 1, &["default", "ops"])?.as_ref(),
            Some(&first)
        );
        assert!(matches!(
            set(&mut store, 0, &["ops"]),
            Err(Error::Conflict(_))
        ));
        project(&mut store, "later", "Later project");
        assert!(read(&store, KEY, "later")?.is_none());
        assert_eq!(
            read(&store, KEY, "ops")?
                .map(|project| project.grant)
                .as_ref(),
            Some(&first)
        );
        assert!(matches!(
            read(&store, RUNNER, "ops"),
            Err(Error::Unauthorized)
        ));
        let second = set(&mut store, 1, &["ops"])?.unwrap();
        assert!(read(&store, KEY, "default")?.is_none());
        assert_eq!(second.key_audit_id, first.key_audit_id);
        assert!(second.sequence > first.sequence);
        let revoked = set(&mut store, 2, &[])?.unwrap();
        assert!(revoked.sequence > second.sequence);
        assert_eq!(revoked.key_audit_id, first.key_audit_id);
        assert!(read(&store, KEY, "ops")?.is_none());
        assert!(set(&mut store, 3, &[])?.is_none());
        assert!(integration_keys::authorize(&store.db, &store.keys, Proof::Bearer(KEY)).is_ok());
        verify(&store.db)?;
        drop(store);

        let store = open(&path, Some(KEY))?;
        assert_eq!(
            latest_grant(
                &store.db,
                integration_keys::integration_id(&store.db, ACTOR_NAME)?
            )?,
            Some(revoked)
        );
        assert!(read(&store, KEY, "ops")?.is_none());
        Ok(())
    }

    #[test]
    fn all_includes_later_projects_from_their_creation_sequence() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("source");
        let mut store = open(&path, Some(KEY))?;
        let default_issue = store
            .create(
                USER,
                None,
                CreateIssue {
                    workflow_id: None,
                    request_id: Uuid::new_v4(),

                    title: "check configured access".into(),

                    description: None,
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )?
            .issue_id;
        let selected = set(&mut store, 0, &["default"])?.unwrap();
        assert_eq!(selected.scope, GrantScope::Selected);
        assert_eq!(
            store.actor_workflow(default_issue, KEY)?.view.issue_id,
            default_issue
        );

        let all = store
            .fixture_set_external_project_grant(USER, 1, GrantRequest::All)?
            .unwrap();
        assert_eq!(all.scope, GrantScope::All);
        assert_eq!(all.generation, 2);
        assert_eq!(all.key_audit_id, selected.key_audit_id);
        assert!(all.sequence > selected.sequence);
        assert_eq!(
            read(&store, KEY, "default")?.unwrap().replay_floor,
            all.sequence
        );
        assert!(read(&store, KEY, "ops")?.is_none());
        assert!(matches!(
            store.fixture_set_external_project_grant(USER, 1, GrantRequest::All),
            Err(Error::Conflict(_))
        ));

        project(&mut store, "ops", "Operations");
        let creation = activity::high_water(&store.db)?;
        assert!(creation > all.sequence);
        drop(store);

        let mut store = open(&path, Some(KEY))?;
        let authorized = read(&store, KEY, "ops")?.unwrap();
        assert_eq!(authorized.grant, all);
        assert_eq!(authorized.replay_floor, creation);
        assert_eq!(
            store.fixture_set_external_project_grant(USER, 2, GrantRequest::All)?,
            Some(all)
        );
        assert!(matches!(
            explicit_grant(&store.db, &store.keys, KEY, "different-actor", "ops"),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            read(&store, NEW_KEY, "ops"),
            Err(Error::Unauthorized)
        ));

        let retained = set(&mut store, 2, &["ops"])?.unwrap();
        let readback = read(&store, KEY, "ops")?.unwrap();
        assert_eq!(readback.replay_floor, retained.sequence);
        assert!(readback.replay_floor > creation);
        assert_eq!(readback.grant, retained);
        let revoked = set(&mut store, 3, &[])?.unwrap();
        assert_eq!(revoked.scope, GrantScope::Revoked);
        assert!(read(&store, KEY, "ops")?.is_none());
        assert!(matches!(
            store.actor_workflow(default_issue, KEY),
            Err(Error::Unauthorized)
        ));
        verify(&store.db)?;
        let malformed = store.db.transaction()?;
        malformed.execute(
            "INSERT INTO external_project_grant_members SELECT grant_id,'default' FROM external_project_grants WHERE generation=2",
            [],
        )?;
        assert!(verify(&malformed).is_err());
        Ok(())
    }

    #[test]
    fn rotation_preserves_grant_identity_but_revocation_retires_it() -> anyhow::Result<()> {
        use crate::integration_key::{Change, Mutation, Operation};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("source");
        let mut store = open(&path, Some(KEY))?;
        project(&mut store, "ops", "Operations");
        let original = store
            .fixture_set_external_project_grant(USER, 0, GrantRequest::All)?
            .unwrap();
        let old = store.integration_key(USER, ACTOR_NAME)?;
        let Mutation::Provisioned(new) = store.change_integration_key(
            USER,
            ACTOR_NAME,
            Change {
                expected: Some(old.version),
                operation: Operation::Rotate,
            },
        )?
        else {
            unreachable!()
        };
        assert_eq!(new.view.integration_id, old.integration_id);
        assert_eq!(read(&store, &new.bearer, "ops")?.unwrap().grant, original);
        assert!(matches!(read(&store, KEY, "ops"), Err(Error::Unauthorized)));
        drop(store);
        let mut store = open(&path, None)?;
        assert_eq!(read(&store, &new.bearer, "ops")?.unwrap().grant, original);
        store.change_integration_key(
            USER,
            ACTOR_NAME,
            Change {
                expected: Some(new.view.version),
                operation: Operation::Revoke,
            },
        )?;
        assert!(matches!(
            read(&store, &new.bearer, "ops"),
            Err(Error::Unauthorized)
        ));
        assert_eq!(
            latest_grant(
                &store.db,
                integration_keys::integration_id(&store.db, ACTOR_NAME)?
            )?
            .unwrap()
            .scope,
            GrantScope::Revoked
        );
        let inactive = store.integration_key(USER, ACTOR_NAME)?;
        let Mutation::Provisioned(next) = store.change_integration_key(
            USER,
            ACTOR_NAME,
            Change {
                expected: Some(inactive.version),
                operation: Operation::Register,
            },
        )?
        else {
            unreachable!()
        };
        assert_eq!(next.view.integration_id, original.key_audit_id);
        assert!(read(&store, &next.bearer, "ops")?.is_none());
        verify(&store.db)?;
        Ok(())
    }

    #[test]
    fn verify_rejects_an_active_grant_with_no_active_credential() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut fixture = open(&root.path().join("source"), Some(KEY))?;
        project(&mut fixture, "ops", "Operations");
        fixture.fixture_set_external_project_grant(USER, 0, GrantRequest::All)?;
        fixture.db.execute(
            "UPDATE integration_key SET credential_id=NULL, locator=NULL, verifier=NULL",
            [],
        )?;
        assert!(
            verify(&fixture.db)
                .unwrap_err()
                .to_string()
                .contains("no active integration credential")
        );
        Ok(())
    }

    #[test]
    fn offline_rejects_unauthorized_persisted_actor_routes() -> anyhow::Result<()> {
        use crate::backup;
        const ERROR: &str = "invalid persisted qualified actor route";
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let bundle = root.path().join("bundle");
        let restored = root.path().join("restored");
        let refused = root.path().join("refused");
        let reference = schema_reference()?;
        let mut store = open(&source, Some(KEY))?;
        for (id, name) in [("ops", "Operations"), ("peer", "Peer")] {
            project(&mut store, id, name);
        }
        store.create_in_project(
            "ops",
            CreateIssue {
                workflow_id: None,
                title: "Qualified actor work".into(),
                description: None,
                request_id: Uuid::new_v4(),

                blocked_by: Default::default(),
                blocks: Default::default(),
                duplicate_of: None,
            },
        )?;
        store.install_destination(
            USER,
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}
"#
                .into(),
            },
        )?;
        set(&mut store, 0, &["ops"])?;
        let grant = set(&mut store, 1, &["ops", "peer"])?.unwrap();
        let route = store.next_destination("ops")?.unwrap().evaluate().unwrap();
        store.publish_destination("ops", route)?;
        drop(store);

        backup::backup(&source, &bundle, &reference)?;
        backup::verify(&bundle, &reference)?;
        backup::restore(&bundle, &restored, &reference)?;
        let mut restored_store = open(&restored.join("shunt.sqlite"), Some(KEY))?;
        assert!(matches!(
            restored_store.next_actor_destination(&mut Default::default())?,
            agent_work::ActorRouteTurn::Done
        ));
        assert!(restored_store.db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM agent_routes)
                AND NOT EXISTS(SELECT 1 FROM actor_route_projection)",
            [],
            |row| row.get::<_, bool>(0),
        )?);
        assert_eq!(
            restored_store.db.query_row(
                "SELECT r.grant_id FROM actor_route_activity r JOIN activity a USING(sequence)
                 WHERE a.kind='route_entered' AND r.project_id='ops'",
                [],
                |row| row.get::<_, String>(0),
            )?,
            grant.grant_id.to_string()
        );
        drop(restored_store);

        let image = bundle.join("shunt.sqlite");
        let manifest_path = bundle.join("manifest.json");
        let original = std::fs::read(&image)?;
        let metadata = std::fs::read(&manifest_path)?;
        for (case, defect, expected) in [
            (
                "out of scope",
                "DELETE FROM external_project_grant_members
                  WHERE grant_id=(SELECT grant_id FROM external_project_grants WHERE generation=2) AND project_id='ops'",
                "invalid qualified actor activity lineage",
            ),
            (
                "wrong issue project",
                "UPDATE agent_routes SET project_id='peer'",
                ERROR,
            ),
            (
                "restore hold",
                "UPDATE restore_control SET restore_id=?1",
                "invalid integration key state",
            ),
            ("audience after grant revocation", "", "invalid qualified actor activity lineage"),
            (
                "activity under a superseded grant",
                "UPDATE actor_route_activity SET grant_id=
                  (SELECT grant_id FROM external_project_grants WHERE generation=1)
                 WHERE sequence=(SELECT sequence FROM activity WHERE kind='route_entered')",
                "invalid qualified actor activity lineage",
            ),
            (
                "activity attributed to the wrong granted project",
                "UPDATE actor_route_activity SET project_id='peer'
                 WHERE sequence=(SELECT sequence FROM activity WHERE kind='route_entered')",
                "invalid qualified actor activity lineage",
            ),
            (
                "activity attributed to the wrong named actor",
                "UPDATE activity SET route_actor='other'
                 WHERE kind='route_entered'",
                "invalid qualified actor activity lineage",
            ),
            (
                "missing activity lineage",
                "DELETE FROM actor_route_activity
                 WHERE sequence=(SELECT sequence FROM activity WHERE kind='route_entered')",
                "invalid qualified actor activity lineage",
            ),
        ] {
            std::fs::write(&image, &original)?;
            let mut db = Connection::open(&image)?;
            db.pragma_update(None, "foreign_keys", true)?;
            if case == "audience after grant revocation" {
                let tx = db.transaction()?;
                retire(&tx, integration_keys::integration_id(&tx, ACTOR_NAME)?, "server")?;
                tx.execute(
                    "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
                     SELECT 'route_entered','server',issue_id,state_id,issue_version,target FROM agent_routes",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO actor_route_activity(sequence,issue_id,grant_id,project_id)
                     SELECT ?1,issue_id,?2,project_id FROM agent_routes",
                    params![tx.last_insert_rowid(), grant.grant_id.to_string()],
                )?;
                tx.commit()?;
            } else if case == "restore hold" {
                db.execute(defect, [Uuid::new_v4().to_string()])?;
            } else {
                assert_eq!(db.execute(defect, [])?, 1, "{case}");
            }
            assert_eq!(
                db.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?,
                "ok"
            );
            assert!(
                db.prepare("PRAGMA foreign_key_check")?
                    .query([])?
                    .next()?
                    .is_none()
            );
            // Full verification rejects the held credential before verifying
            // the grants. Verify the refusal at the grant boundary too.
            let direct_expected = if case == "restore hold" {
                "active project grant has no active integration credential"
            } else {
                expected
            };
            let direct_error = verify(&db).unwrap_err();
            assert!(
                direct_error.to_string().contains(direct_expected),
                "{case}: {direct_error}"
            );
            drop(db);

            let bytes = std::fs::read(&image)?;
            let mut manifest: Value = serde_json::from_slice(&metadata)?;
            manifest["bytes"] = json!(bytes.len());
            manifest["sha256"] = json!(hex::encode(ring::digest::digest(
                &ring::digest::SHA256,
                &bytes
            )));
            std::fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
            match open(&image, Some(KEY)) {
                Err(error) => assert!(error.to_string().contains(expected), "{case}: {error}"),
                Ok(_) => anyhow::bail!("{case}: startup accepted invalid route"),
            }
            for result in [
                backup::verify(&bundle, &reference),
                backup::restore(&bundle, &refused, &reference),
            ] {
                assert!(result.unwrap_err().to_string().contains(expected), "{case}");
            }
            assert!(!refused.exists(), "{case}: invalid restore published");
            assert_eq!(std::fs::read(&image)?, bytes, "{case}: source changed");
        }
        Ok(())
    }

    #[test]
    fn event_audiences_reject_a_granted_actor_outside_the_historical_route() -> anyhow::Result<()> {
        use crate::{
            integration_key::{Change, Operation},
            issue_comments::{AppendComment, CommentTarget},
        };

        let root = tempfile::tempdir()?;
        let mut store = open(&root.path().join("db"), Some(KEY))?;
        project(&mut store, "ops", "Operations");
        let create = |store: &mut Store, title: &str| {
            store.create_in_project(
                "ops",
                CreateIssue {
                    workflow_id: None,
                    title: title.into(),
                    description: None,
                    request_id: Uuid::new_v4(),
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )
        };
        let routed = create(&mut store, "Routed prerequisite")?.issue_id;
        store.change_integration_key(
            USER,
            "other",
            Change {
                expected: None,
                operation: Operation::Register,
            },
        )?;
        let observed = store.external_project_grant(USER, "other")?.version;
        let foreign_grant = store
            .set_external_project_grant(
                USER,
                "other",
                observed,
                DesiredGrant::All {
                    capabilities: Capabilities::new(),
                },
            )?
            .version
            .grant_id
            .unwrap()
            .to_string();
        set(&mut store, 0, &["ops"])?;
        store.install_destination(
            USER,
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}
"#
                .into(),
            },
        )?;
        let route = store.next_destination("ops")?.unwrap().evaluate().unwrap();
        store.publish_destination("ops", route)?;
        let reference = routed.to_string();
        let comment = store.append_comment(
            USER,
            CommentTarget::Scoped {
                project: "ops",
                reference: &reference,
            },
            Ok(AppendComment {
                body: "A real visible comment".into(),
                base_version: None,
                blind: true,
                request_id: Uuid::new_v4(),
            }),
        )?;
        let dependent = create(&mut store, "Related dependent")?.issue_id;
        store.set_blocker(USER, dependent, routed, true)?;
        verify(&store.db)?;

        let rejects = |db: &Connection| {
            assert!(
                verify(db)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid qualified actor activity lineage")
            );
        };
        {
            let tx = store.db.transaction()?;
            assert_eq!(
                tx.execute(
                    "UPDATE actor_route_activity SET grant_id=? WHERE sequence=? AND related=0",
                    params![foreign_grant, comment.sequence],
                )?,
                1,
            );
            rejects(&tx);
        }
        {
            let tx = store.db.transaction()?;
            assert_eq!(
                tx.execute(
                    "INSERT INTO actor_route_activity(sequence,issue_id,grant_id,project_id,related)
                     SELECT r.sequence,r.issue_id,?1,i.project_id,1
                     FROM activity_related r JOIN issues i ON i.id=r.issue_id
                     JOIN activity a ON a.sequence=r.sequence
                     WHERE r.issue_id=?2 AND a.issue_id=?3",
                    params![foreign_grant, reference, dependent.to_string()],
                )?,
                1,
            );
            rejects(&tx);
        }
        verify(&store.db)?;
        Ok(())
    }

    #[test]
    fn empty_and_revoked_grant_versions_cannot_cross_enrollment_or_restore() -> anyhow::Result<()> {
        use crate::{
            backup,
            integration_key::{Change, Mutation, Operation},
        };

        let directory = tempfile::tempdir()?;
        let source = directory.path().join("source");
        let bundle = directory.path().join("bundle");
        let target = directory.path().join("target");
        let reference = schema_reference()?;
        let mut store = open(&source, None)?;
        let key_change = |store: &mut Store, actor, operation| {
            let expected = store
                .integration_key(USER, actor)
                .ok()
                .map(|key| key.version);
            store.change_integration_key(
                USER,
                actor,
                Change {
                    expected,
                    operation,
                },
            )
        };
        for actor in ["empty", "revoked"] {
            assert!(matches!(
                key_change(&mut store, actor, Operation::Register)?,
                Mutation::Provisioned(_)
            ));
        }
        let empty = store.external_project_grant(USER, "empty")?.version;
        assert_eq!(empty.generation, 0);
        assert_eq!(empty.grant_id, None);
        let revoked_start = store.external_project_grant(USER, "revoked")?.version;
        let granted = store.set_external_project_grant(
            USER,
            "revoked",
            revoked_start,
            DesiredGrant::All {
                capabilities: Capabilities::new(),
            },
        )?;
        let revoked = store.set_external_project_grant(
            USER,
            "revoked",
            granted.version,
            DesiredGrant::Revoked {},
        )?;
        let assert_stale = |store: &mut Store, actor, stale: GrantVersion| {
            let before = store.external_project_grant(USER, actor)?.version;
            assert_eq!(
                (stale.generation, stale.grant_id),
                (before.generation, before.grant_id)
            );
            assert_ne!(stale.binding, before.binding);
            let sequence = activity::high_water(&store.db)?;
            assert!(matches!(
                store.set_external_project_grant(
                    USER,
                    actor,
                    stale,
                    DesiredGrant::All {
                        capabilities: Capabilities::new(),
                    }
                ),
                Err(Error::Conflict("stale external project grant version"))
            ));
            assert_eq!(store.external_project_grant(USER, actor)?.version, before);
            assert_eq!(activity::high_water(&store.db)?, sequence);
            Ok::<_, Error>(())
        };

        key_change(&mut store, "empty", Operation::Revoke)?;
        let inactive = store.external_project_grant(USER, "empty")?.version;
        key_change(&mut store, "empty", Operation::Register)?;
        assert_stale(&mut store, "empty", empty)?;
        assert_stale(&mut store, "empty", inactive)?;
        let empty = store.external_project_grant(USER, "empty")?.version;
        drop(store);

        backup::backup(&source, &bundle, &reference)?;
        let mut store = open(&source, None)?;
        key_change(&mut store, "post-snapshot", Operation::Register)?;
        let original = store.external_project_grant(USER, "post-snapshot")?.version;
        drop(store);
        let restored = backup::restore(&bundle, &target, &reference)?;
        let mut store = open(&target.join("shunt.sqlite"), None)?;
        store.activate_restored(USER, restored.restore.unwrap().restore_id, true)?;
        for (actor, stale) in [
            ("empty", empty),
            ("revoked", revoked.version),
            ("post-snapshot", original),
        ] {
            key_change(&mut store, actor, Operation::Register)?;
            assert_stale(&mut store, actor, stale)?;
            let observed = store.external_project_grant(USER, actor)?.version;
            let grant = store.set_external_project_grant(
                USER,
                actor,
                observed,
                DesiredGrant::All {
                    capabilities: Capabilities::new(),
                },
            )?;
            assert_eq!(grant.scope, Scope::All);
            assert_eq!(grant.version.binding, observed.binding);
        }
        Ok(())
    }

    #[test]
    fn restore_of_an_older_grant_requires_explicit_regrant_and_rejects_bad_history()
    -> anyhow::Result<()> {
        use crate::backup;
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let source = root.join("source");
        let bundle = root.join("bundle");
        let target = root.join("restored");
        let reference = schema_reference()?;
        let mut store = open(&source, Some(KEY))?;
        project(&mut store, "ops", "Operations");
        let original = set(&mut store, 0, &["ops"])?.unwrap();
        project(&mut store, "later", "Later project");
        let all = store
            .fixture_set_external_project_grant(USER, 1, GrantRequest::All)?
            .unwrap();
        assert_eq!(all.key_audit_id, original.key_audit_id);
        drop(store);
        backup::backup(&source, &bundle, &reference)?;
        let mut store = open(&source, Some(KEY))?;
        let source_revoked = set(&mut store, 2, &[])?.unwrap();
        let source_revoked_version = store.external_project_grant(USER, ACTOR_NAME)?.version;
        let source_regrant = set(&mut store, 3, &["ops"])?.unwrap();
        let source_regrant_version = store.external_project_grant(USER, ACTOR_NAME)?.version;
        drop(store);

        let report = backup::restore(&bundle, &target, &reference)?;
        let restore_id = report.restore.unwrap().restore_id;
        let mut store = open(&target.join("shunt.sqlite"), Some(KEY))?;
        let revoked = latest_grant(
            &store.db,
            integration_keys::integration_id(&store.db, ACTOR_NAME)?,
        )?
        .unwrap();
        assert_eq!(revoked.scope, GrantScope::Revoked);
        assert_eq!(revoked.key_audit_id, original.key_audit_id);
        assert_eq!(revoked.generation, 3);
        assert!(matches!(read(&store, KEY, "ops"), Err(Error::Unauthorized)));
        assert!(matches!(
            read(&store, KEY, "later"),
            Err(Error::Unauthorized)
        ));
        let held_version = store.external_project_grant(USER, ACTOR_NAME)?.version;
        assert_eq!(held_version.generation, revoked.generation);
        assert_eq!(held_version.grant_id, Some(revoked.grant_id));
        let selected = || DesiredGrant::Selected {
            capabilities: Capabilities::new(),
            project_ids: vec!["ops".into()],
        };
        assert!(matches!(
            store.set_external_project_grant(USER, ACTOR_NAME, held_version, selected()),
            Err(Error::Conflict("dispatch held after restore"))
        ));
        drop(store);

        let mut store = open(&target.join("shunt.sqlite"), Some(KEY))?;
        store.activate_restored(USER, restore_id, true)?;
        assert!(matches!(read(&store, KEY, "ops"), Err(Error::Unauthorized)));
        assert!(matches!(
            read(&store, KEY, "later"),
            Err(Error::Unauthorized)
        ));
        let restored_version = store.external_project_grant(USER, ACTOR_NAME)?.version;
        assert_eq!(source_revoked.generation, restored_version.generation);
        assert_ne!(Some(source_revoked.grant_id), restored_version.grant_id);
        let activity = activity::high_water(&store.db)?;
        assert!(matches!(
            store.set_external_project_grant(USER, ACTOR_NAME, source_revoked_version, selected()),
            Err(Error::Conflict("stale external project grant version"))
        ));
        assert_eq!(activity::high_water(&store.db)?, activity);
        assert_eq!(
            store.external_project_grant(USER, ACTOR_NAME)?.version,
            restored_version
        );
        let fresh = store.fixture_register_integration(USER)?;
        let enrolled_version = store.external_project_grant(USER, ACTOR_NAME)?.version;
        store.set_external_project_grant(USER, ACTOR_NAME, enrolled_version, selected())?;
        let restored_regrant = latest_grant(
            &store.db,
            integration_keys::integration_id(&store.db, ACTOR_NAME)?,
        )?
        .unwrap();
        assert_eq!(restored_regrant.generation, 4);
        assert_eq!(restored_regrant.generation, source_regrant.generation);
        assert_ne!(restored_regrant.sequence, source_regrant.sequence);
        assert_eq!(restored_regrant.key_audit_id, source_regrant.key_audit_id);
        assert_ne!(restored_regrant.grant_id, source_regrant.grant_id);
        let activity = activity::high_water(&store.db)?;
        assert!(matches!(
            store.set_external_project_grant(USER, ACTOR_NAME, source_regrant_version, selected()),
            Err(Error::Conflict("stale external project grant version"))
        ));
        let regrant_version = store.external_project_grant(USER, ACTOR_NAME)?.version;
        let repeated =
            store.set_external_project_grant(USER, ACTOR_NAME, regrant_version, selected())?;
        assert_eq!(repeated.version, regrant_version);
        assert_eq!(activity::high_water(&store.db)?, activity);
        drop(store);
        let store = open(&target.join("shunt.sqlite"), Some(KEY))?;
        assert_eq!(
            read(&store, &fresh, "ops")?.unwrap().grant,
            restored_regrant
        );
        drop(store);

        let image = bundle.join("shunt.sqlite");
        let manifest_path = bundle.join("manifest.json");
        let invalid = root.join("invalid");
        let clean = std::fs::read(&image)?;
        for (corruption, error) in [
            (
                "UPDATE external_project_grant_members SET project_id='later' WHERE grant_id=(SELECT grant_id FROM external_project_grants WHERE generation=1);",
                "invalid external project grant history",
            ),
            (
                "UPDATE external_project_grant_members SET grant_id=(SELECT key_audit_id FROM external_project_grants WHERE generation=1)
                 WHERE grant_id=(SELECT grant_id FROM external_project_grants WHERE generation=1);
                 UPDATE external_project_grants SET grant_id=key_audit_id WHERE generation=1;",
                "invalid external project grant ID",
            ),
        ] {
            std::fs::write(&image, &clean)?;
            let mut db = Connection::open(&image)?;
            db.pragma_update(None, "foreign_keys", true)?;
            let tx = db.transaction()?;
            tx.pragma_update(None, "defer_foreign_keys", true)?;
            tx.execute_batch(corruption)?;
            tx.commit()?;
            assert!(db.prepare("PRAGMA foreign_key_check")?.query([])?.next()?.is_none());
            drop(db);
            let bytes = std::fs::read(&image)?;
            let mut manifest: Value = serde_json::from_slice(&std::fs::read(&manifest_path)?)?;
            manifest["bytes"] = json!(bytes.len());
            manifest["sha256"] = json!(hex::encode(ring::digest::digest(
                &ring::digest::SHA256,
                &bytes
            )));
            std::fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
            for result in [
                backup::verify(&bundle, &reference),
                backup::restore(&bundle, &invalid, &reference),
            ] {
                assert!(result.unwrap_err().to_string().contains(error));
            }
            assert!(!invalid.exists());
        }
        Ok(())
    }
}
