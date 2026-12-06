//! Durable qualified grants for the one configured integration.
//!
//! A grant is bound to the principal, not its current bearer incarnation.

use super::*;
use crate::integration_grant::{DesiredGrant, GrantVersion, GrantView, MAX_PROJECTS, Scope};
use std::collections::BTreeSet;

use integration_keys::{ACTOR as ACTOR_NAME, Principal, Proof};
const GRANTED: &str = "external_project_granted";
const REVOKED: &str = "external_project_revoked";

#[cfg(test)]
pub(crate) enum GrantRequest<'a> {
    Selected(&'a [String]),
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrantScope {
    Selected,
    All,
    Revoked,
}

impl GrantScope {
    fn as_str(self) -> &'static str {
        match self {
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

fn latest(db: &Connection) -> Result<Option<GrantObservation>> {
    let row = db
        .query_row(
            "SELECT generation,grant_id,key_audit_id,sequence,scope
             FROM external_project_grants ORDER BY generation DESC LIMIT 1",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    row.map(|(generation, grant_id, key_audit_id, sequence, scope)| {
        let scope = match scope.as_str() {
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
        })
    })
    .transpose()
}

fn write(
    tx: &Transaction<'_>,
    previous: i64,
    audit_id: Uuid,
    scope: GrantScope,
    projects: &BTreeSet<&str>,
    actor: &str,
) -> Result<GrantObservation> {
    let generation = previous.checked_add(1).ok_or(Error::Conflict(
        "external project grant generation exhausted",
    ))?;
    let grant_id = Uuid::new_v4();
    let kind = if scope.active() { GRANTED } else { REVOKED };
    let sequence = activity::record_instance_event(tx, kind, actor)?;
    tx.execute(
        "INSERT INTO external_project_grants(generation,grant_id,sequence,key_audit_id,scope) VALUES(?,?,?,?,?)",
        params![generation, grant_id.to_string(), sequence, audit_id.to_string(), scope.as_str()],
    )?;
    for project in projects {
        tx.execute(
            "INSERT INTO external_project_grant_members(generation,project_id) VALUES(?,?)",
            params![generation, project],
        )?;
    }
    Ok(GrantObservation {
        generation,
        grant_id,
        key_audit_id: audit_id,
        sequence,
        scope,
    })
}

// Credential revocation and offline restore pass no active principal and
// retire the grant in the same transaction as credential invalidation.
pub(crate) fn retire(tx: &Transaction<'_>, author: &str) -> Result<()> {
    if let Some(grant) = latest(tx)?
        && grant.scope.active()
    {
        write(
            tx,
            grant.generation,
            grant.key_audit_id,
            GrantScope::Revoked,
            &BTreeSet::new(),
            author,
        )?;
    }
    Ok(())
}

impl GrantObservation {
    fn version(&self) -> GrantVersion {
        GrantVersion {
            generation: self.generation,
            grant_id: Some(self.grant_id),
        }
    }
}

fn view(db: &Connection, grant: Option<&GrantObservation>) -> Result<GrantView> {
    let Some(grant) = grant else {
        return Ok(GrantView {
            version: GrantVersion::default(),
            scope: Scope::None,
            project_ids: Vec::new(),
        });
    };
    let (scope, project_ids) = match grant.scope {
        GrantScope::Selected => {
            let mut query = db.prepare(
                "SELECT project_id FROM external_project_grant_members WHERE generation=? ORDER BY project_id",
            )?;
            let ids = query
                .query_map([grant.generation], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;
            (Scope::Selected, ids)
        }
        GrantScope::All => (Scope::All, Vec::new()),
        GrantScope::Revoked => (Scope::Revoked, Vec::new()),
    };
    Ok(GrantView {
        version: grant.version(),
        scope,
        project_ids,
    })
}

impl Store {
    pub(crate) fn external_project_grant(&self, user: &str) -> Result<GrantView> {
        self.owner_issue_project(user, None)?;
        let current = latest(&self.db)?;
        view(&self.db, current.as_ref())
    }

    pub(crate) fn set_external_project_grant(
        &mut self,
        user: &str,
        expected: GrantVersion,
        request: DesiredGrant,
    ) -> Result<GrantView> {
        self.owner_issue_project(user, None)?;
        let (scope, projects) = match request {
            DesiredGrant::All {} => (GrantScope::All, Vec::new()),
            DesiredGrant::Revoked {} => (GrantScope::Revoked, Vec::new()),
            DesiredGrant::Selected { project_ids } => {
                if project_ids.is_empty() {
                    return Err(Error::Invalid("selected grant needs at least one project"));
                }
                (GrantScope::Selected, project_ids)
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
        let current = latest(&tx)?;
        let version = current
            .as_ref()
            .map_or_else(GrantVersion::default, GrantObservation::version);
        if expected != version {
            return Err(Error::Conflict("stale external project grant version"));
        }
        let audit_id = if scope == GrantScope::Revoked {
            let Some(grant) = current.as_ref().filter(|grant| grant.scope.active()) else {
                return view(&tx, current.as_ref());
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
            let audit_id = integration_keys::active(&tx)?
                .map(|principal| principal.integration)
                .ok_or(Error::Conflict("no external credential configured"))?;
            if let Some(grant) = current.as_ref()
                && grant.scope == scope
                && grant.key_audit_id == audit_id
            {
                let current_view = view(&tx, Some(grant))?;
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
        let grant = write(&tx, version.generation, audit_id, scope, &selected, "user")?;
        let updated = view(&tx, Some(&grant))?;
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
        let current = latest(&self.db)?;
        let expected = GrantVersion {
            generation: expected_generation,
            grant_id: current.as_ref().map(|grant| grant.grant_id),
        };
        let request = match request {
            GrantRequest::All => DesiredGrant::All {},
            GrantRequest::Selected([]) => DesiredGrant::Revoked {},
            GrantRequest::Selected(projects) => DesiredGrant::Selected {
                project_ids: projects.to_vec(),
            },
        };
        let revoke = matches!(request, DesiredGrant::Revoked {});
        let result = self.set_external_project_grant(user, expected, request)?;
        if revoke && result.version == expected {
            return Ok(None);
        }
        latest(&self.db)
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
    if actor != ACTOR_NAME {
        return Err(Error::Unauthorized);
    }
    configured_for(
        db,
        integration_keys::authorize(db, keys, Proof::Bearer(key))?,
        project,
    )
}

pub(super) fn configured_grant(db: &Connection) -> Result<Option<GrantObservation>> {
    let Some(principal) = integration_keys::active(db)? else {
        return Ok(None);
    };
    Ok(latest(db)?
        .filter(|grant| grant.scope.active() && principal.integration == grant.key_audit_id))
}

pub(super) fn configured_project_grant(
    db: &Connection,
    project: &str,
) -> Result<Option<ProjectGrant>> {
    let Some(principal) = integration_keys::active(db)? else {
        return Ok(None);
    };
    configured_for(db, principal, project)
}

fn configured_for(
    db: &Connection,
    principal: Principal,
    project: &str,
) -> Result<Option<ProjectGrant>> {
    let Some(grant) = latest(db)?
        .filter(|grant| grant.scope.active() && principal.integration == grant.key_audit_id)
    else {
        return Ok(None);
    };
    let creation: Option<i64> = db
        .query_row(
            "SELECT a.sequence FROM projects p JOIN activity a ON a.project_id=p.id
             WHERE p.id=?1 AND a.project_default_workflow_revision=1 AND a.kind='project_created'
               AND (?2 OR EXISTS(
                  SELECT 1 FROM external_project_grant_members WHERE generation=?3 AND project_id=p.id
               ))",
            params![project, grant.scope == GrantScope::All, grant.generation],
            |r| r.get(0),
        )
        .optional()?;
    Ok(creation.map(|sequence| ProjectGrant {
        replay_floor: grant.sequence.max(sequence),
        grant,
        principal,
    }))
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    anyhow::ensure!(
        !latest(db)?.is_some_and(|grant| grant.scope.active())
            || integration_keys::active(db)?.is_some(),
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
           WINDOW revisions AS (ORDER BY g.generation)
         ), member_counts AS (
           SELECT generation, count(*) AS projects
           FROM external_project_grant_members GROUP BY generation
         )
         SELECT EXISTS(
           SELECT 1 FROM history h LEFT JOIN member_counts m USING(generation)
           WHERE generation<>ordinal OR sequence<=previous_sequence OR valid_subject IS NOT 1
             OR kind NOT IN ('external_project_granted','external_project_revoked')
             OR (kind='external_project_granted' AND (
                  NOT ((scope='selected' AND coalesce(m.projects,0) BETWEEN 1 AND ?1)
                    OR (scope='all' AND m.projects IS NULL))
                  OR (previous_kind='external_project_granted' AND previous_key<>key_audit_id)))
             OR (kind='external_project_revoked' AND (
                  scope<>'revoked' OR m.projects IS NOT NULL OR previous_kind IS NOT 'external_project_granted'
                  OR previous_key<>key_audit_id))
         ) OR EXISTS(
           SELECT 1 FROM activity a LEFT JOIN external_project_grants g USING(sequence)
           WHERE a.kind IN ('external_project_granted','external_project_revoked') AND g.generation IS NULL
         ) OR EXISTS(
           SELECT 1 FROM external_project_grant_members m
           LEFT JOIN external_project_grants g USING(generation)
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
    let invalid_route: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM agent_routes r WHERE r.grant_id IS NOT NULL
              AND NOT EXISTS(SELECT 1 FROM current_qualified_route_grants g
                             WHERE g.issue_id=r.issue_id)
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(!invalid_route, "invalid persisted qualified actor route");
    // Historical events retain their grant after withdrawal or held restore.
    // Check the projected issue, the grant's lifetime and the project's birth.
    let invalid_lineage: bool = db.query_row(
        "WITH provenance AS (
            SELECT sequence,issue_id,route_actor,route_project_id,route_grant_id FROM activity
            WHERE route_actor IS NOT NULL OR route_project_id IS NOT NULL OR route_grant_id IS NOT NULL
            UNION ALL
            SELECT sequence,issue_id,route_actor,route_project_id,route_grant_id
            FROM route_activity_related
         )
         SELECT EXISTS(
            SELECT 1 FROM provenance r
            LEFT JOIN issues i ON i.id=r.issue_id
            LEFT JOIN external_project_grants g ON g.grant_id=r.route_grant_id
            LEFT JOIN external_project_grants next ON next.generation=g.generation+1
            LEFT JOIN activity created ON created.project_id=i.project_id
              AND created.project_default_workflow_revision=1 AND created.kind='project_created'
            WHERE i.id IS NULL
              OR (i.project_id='default' AND (r.route_project_id IS NOT NULL OR r.route_grant_id IS NOT NULL))
              OR (i.project_id<>'default' AND (
                   r.route_actor IS NOT 'tracer' OR r.route_project_id IS NOT i.project_id
                   OR g.sequence IS NULL OR r.sequence<=g.sequence
                   OR created.sequence IS NULL OR r.sequence<=created.sequence
                   OR r.sequence>=next.sequence
                   OR NOT (g.scope='all' OR (g.scope='selected' AND EXISTS(
                        SELECT 1 FROM external_project_grant_members m
                        WHERE (m.generation,m.project_id)=(g.generation,i.project_id))))))
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(!invalid_lineage, "invalid qualified actor activity lineage");
    // The state write withdraws the authorized route immediately before
    // recording the transition. The two rows must agree on the grant and
    // issue change even when a later grant has replaced it.
    let invalid_action: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM activity a JOIN issues i ON i.id=a.issue_id
             LEFT JOIN activity exit ON exit.sequence=a.sequence-1
             WHERE a.kind='issue_transitioned'
               AND (a.route_grant_id IS NOT NULL
                    OR (i.project_id<>'default' AND a.actor='external:'||?1))
               AND (a.actor IS NOT ('external:'||?1) OR a.run_id IS NOT NULL OR a.claim_id IS NOT NULL
                    OR a.route_grant_id IS NULL OR a.route_project_id IS NOT i.project_id
                    OR exit.kind IS NOT 'route_exited' OR exit.actor IS NOT 'server'
                    OR exit.issue_id IS NOT a.issue_id OR exit.issue_version IS NOT a.issue_version
                    OR exit.workflow_state IS NOT a.from_state
                    OR exit.definition_revision IS NOT a.workflow_revision
                    OR a.definition_revision IS NOT a.workflow_revision
                    OR (a.from_entry_version>0 AND a.from_entry_version<a.issue_version
                        AND a.issue_version<=i.version) IS NOT TRUE
                    OR exit.route_project_id IS NOT a.route_project_id
                    OR exit.route_grant_id IS NOT a.route_grant_id
                    OR NOT EXISTS (
                        SELECT 1 FROM workflow_edges e JOIN workflow_states source
                          ON (source.revision,source.id)=(e.revision,e.source)
                        WHERE (e.revision,e.source,e.action,e.destination)=
                              (a.workflow_revision,a.from_state,a.action,a.workflow_state)
                          AND e.external AND source.kind='active'))
         )",
        [ACTOR_NAME],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        !invalid_action,
        "invalid qualified actor transition attribution"
    );
    anyhow::ensure!(
        restore::identity(db)?.is_none() || !latest(db)?.is_some_and(|grant| grant.scope.active()),
        "held restore contains an active explicit external project grant"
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
        Store::open(
            path,
            Keys::new(&"ab".repeat(32), USER, RUNNER, key)?,
            String::new(),
            None,
        )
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
            store.integration_key(USER)?.integration_id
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
        assert_eq!(latest(&store.db)?, Some(revoked));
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
                    request_id: Uuid::new_v4(),
                    workflow_revision: None,
                    task: "check configured access".into(),
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )?
            .issue_id;
        let selected = set(&mut store, 0, &["default"])?.unwrap();
        assert_eq!(selected.scope, GrantScope::Selected);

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
        assert_eq!(
            store.actor_workflow(default_issue, KEY)?.view.issue_id,
            default_issue
        );
        verify(&store.db)?;
        let malformed = store.db.transaction()?;
        malformed.execute(
            "INSERT INTO external_project_grant_members VALUES(2,'default')",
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
        let old = store.integration_key(USER)?;
        let Mutation::Provisioned(new) = store.change_integration_key(
            USER,
            Change {
                expected: old.version,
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
            Change {
                expected: new.view.version,
                operation: Operation::Revoke,
            },
        )?;
        assert!(matches!(
            read(&store, &new.bearer, "ops"),
            Err(Error::Unauthorized)
        ));
        assert_eq!(latest(&store.db)?.unwrap().scope, GrantScope::Revoked);
        let inactive = store.integration_key(USER)?;
        let Mutation::Provisioned(next) = store.change_integration_key(
            USER,
            Change {
                expected: inactive.version,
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
            "UPDATE integration_key SET credential_id=NULL, verifier=NULL",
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
                task: "Qualified actor work".into(),
                request_id: Uuid::new_v4(),
                workflow_revision: None,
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
            "SELECT NOT EXISTS(SELECT 1 FROM agent_routes WHERE grant_id IS NOT NULL)",
            [],
            |row| row.get::<_, bool>(0),
        )?);
        assert_eq!(
            restored_store.db.query_row(
                "SELECT route_grant_id FROM activity WHERE kind='route_entered' AND route_project_id='ops'",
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
                "historical route grant",
                "UPDATE agent_routes SET grant_id=
                  (SELECT grant_id FROM external_project_grants WHERE generation=1)",
                ERROR,
            ),
            (
                "out of scope",
                "DELETE FROM external_project_grant_members
                  WHERE generation=2 AND project_id='ops'",
                ERROR,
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
            ("latest grant revoked", "", ERROR),
            (
                "activity under a superseded grant",
                "UPDATE activity SET route_grant_id=
                  (SELECT grant_id FROM external_project_grants WHERE generation=1)
                 WHERE kind='route_entered' AND route_project_id='ops'",
                "invalid qualified actor activity lineage",
            ),
            (
                "activity attributed to the wrong granted project",
                "UPDATE activity SET route_project_id='peer'
                 WHERE kind='route_entered' AND route_project_id='ops'",
                "invalid qualified actor activity lineage",
            ),
            (
                "missing activity lineage",
                "UPDATE activity SET route_project_id=NULL,route_grant_id=NULL
                 WHERE kind='route_entered' AND route_project_id='ops'",
                "invalid qualified actor activity lineage",
            ),
        ] {
            std::fs::write(&image, &original)?;
            let mut db = Connection::open(&image)?;
            db.pragma_update(None, "foreign_keys", true)?;
            if case == "latest grant revoked" {
                let tx = db.transaction()?;
                tx.execute_batch("CREATE TEMP TABLE saved_routes AS SELECT * FROM agent_routes")?;
                retire(&tx, "server")?;
                tx.execute_batch("INSERT INTO agent_routes SELECT * FROM saved_routes")?;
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
        let source_regrant = set(&mut store, 3, &["ops"])?.unwrap();
        drop(store);

        let report = backup::restore(&bundle, &target, &reference)?;
        let restore_id = report.restore.unwrap().restore_id;
        let mut store = open(&target.join("shunt.sqlite"), Some(KEY))?;
        let revoked = latest(&store.db)?.unwrap();
        assert_eq!(revoked.scope, GrantScope::Revoked);
        assert_eq!(revoked.key_audit_id, original.key_audit_id);
        assert_eq!(revoked.generation, 3);
        assert!(matches!(read(&store, KEY, "ops"), Err(Error::Unauthorized)));
        assert!(matches!(
            read(&store, KEY, "later"),
            Err(Error::Unauthorized)
        ));
        assert_eq!(
            store.external_project_grant(USER)?.version,
            revoked.version()
        );
        let selected = || DesiredGrant::Selected {
            project_ids: vec!["ops".into()],
        };
        assert!(matches!(
            store.set_external_project_grant(USER, revoked.version(), selected()),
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
        let restored_version = store.external_project_grant(USER)?.version;
        assert_eq!(source_revoked.generation, restored_version.generation);
        assert_ne!(Some(source_revoked.grant_id), restored_version.grant_id);
        let activity = activity::high_water(&store.db)?;
        assert!(matches!(
            store.set_external_project_grant(USER, source_revoked.version(), selected()),
            Err(Error::Conflict("stale external project grant version"))
        ));
        assert_eq!(activity::high_water(&store.db)?, activity);
        assert_eq!(
            store.external_project_grant(USER)?.version,
            restored_version
        );
        let fresh = store.fixture_register_integration(USER)?;
        store.set_external_project_grant(USER, restored_version, selected())?;
        let restored_regrant = latest(&store.db)?.unwrap();
        assert_eq!(restored_regrant.generation, 4);
        assert_eq!(restored_regrant.generation, source_regrant.generation);
        assert_ne!(restored_regrant.sequence, source_regrant.sequence);
        assert_eq!(restored_regrant.key_audit_id, source_regrant.key_audit_id);
        assert_ne!(restored_regrant.grant_id, source_regrant.grant_id);
        let activity = activity::high_water(&store.db)?;
        assert!(matches!(
            store.set_external_project_grant(USER, source_regrant.version(), selected()),
            Err(Error::Conflict("stale external project grant version"))
        ));
        let repeated =
            store.set_external_project_grant(USER, restored_regrant.version(), selected())?;
        assert_eq!(repeated.version, restored_regrant.version());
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
        for (corruption, error) in [
            (
                "UPDATE external_project_grant_members SET project_id='later' WHERE generation=1;",
                "invalid external project grant history",
            ),
            (
                "UPDATE external_project_grant_members SET project_id='ops' WHERE generation=1;
                 UPDATE external_project_grants SET grant_id=key_audit_id WHERE generation=1;",
                "invalid external project grant ID",
            ),
        ] {
            Connection::open(&image)?.execute_batch(corruption)?;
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
