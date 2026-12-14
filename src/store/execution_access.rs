//! Direct user authentication and personal execution consent.

use super::*;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Principal {
    Owner,
    Member(String),
}

impl Principal {
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Owner => "user",
            Self::Member(id) => id,
        }
    }

    /// Routing policy names enrolled users, not the historical owner audit alias.
    pub(super) fn route_id(&self, db: &Connection) -> Result<String> {
        match self {
            Self::Owner if crate::deployment::attached(db)? => Ok(db.query_row(
                "SELECT owner_id FROM main.deployment_instance_binding WHERE singleton=1",
                [],
                |row| row.get(0),
            )?),
            _ => Ok(self.id().to_owned()),
        }
    }
}

pub(crate) use crate::auth::member_fingerprint as fingerprint;

pub(crate) fn direct_principal(db: &Connection, keys: &Keys, bearer: &str) -> Result<Principal> {
    if is_owner(db, keys, bearer)? {
        return Ok(Principal::Owner);
    }
    member_keys::actor(db, keys, bearer).map(|(user, _)| Principal::Member(user))
}

pub(super) fn is_owner(db: &Connection, keys: &Keys, bearer: &str) -> Result<bool> {
    if !crate::deployment::attached(db)? {
        return Ok(keys.user(bearer));
    }
    let Some(proof) = fingerprint(bearer) else {
        return Ok(false);
    };
    let locator = keys.member_locator(&proof);
    owner_locator_active(db, locator.as_ref())
}

pub(super) fn owner_locator_active(db: &Connection, locator: &[u8]) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM registry.deployment_user_credentials c
           JOIN main.deployment_instance_binding b ON b.owner_id=c.user_id
           WHERE c.locator=? AND c.retired=0
         )",
        [locator],
        |row| row.get(0),
    )?)
}

pub(super) fn require_owner(db: &Connection, keys: &Keys, bearer: &str) -> Result<()> {
    if !is_owner(db, keys, bearer)? {
        return Err(Error::Unauthorized);
    }
    Ok(())
}

pub(super) fn initialize_issue(
    tx: &Transaction<'_>,
    issue: &str,
    user: Option<&str>,
) -> Result<()> {
    let (ever_shared, terminal) = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM instance_users WHERE grant_sequence IS NOT NULL),
                EXISTS(SELECT 1 FROM issues i JOIN current_workflow_states s
                       ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
                       WHERE i.id=? AND s.kind='terminal')",
        [issue],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if let Some(user) = shunt::execution_consent::initial_runner_owner(ever_shared, terminal, user)
    {
        tx.execute(
            "UPDATE issues SET initial_runner_user=? WHERE id=?",
            params![user, issue],
        )?;
        tx.execute(
            "INSERT INTO issue_runner_opt_ins(issue_id,user_id,project_id,workflow_id,state_id,issue_number)
             SELECT id,?2,project_id,workflow_id,workflow_state,number FROM issues WHERE id=?1",
            params![issue,user],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_enrolls_a_member_without_receiving_its_key_and_runners_stay_private() {
        let keys = Keys::server(&"a5".repeat(32), "owner-key").unwrap();
        let mut db = Store::open(Path::new(":memory:"), keys, None).unwrap();
        let member_key = format!("sk-shu-{}", "bc".repeat(32));
        let proof = hex::encode(fingerprint(&member_key).unwrap());
        let another = hex::encode(fingerprint(&format!("sk-shu-{}", "cd".repeat(32))).unwrap());
        assert!(
            db.grant_member(&member_key, "alice".into(), &proof)
                .is_err()
        );
        assert!(
            db.grant_member("owner-key", "alice".into(), &proof)
                .unwrap()
                .active
        );
        assert!(
            db.grant_member("owner-key", "alice".into(), &proof)
                .unwrap()
                .active
        );
        assert!(db.grant_member("owner-key", "bob".into(), &proof).is_err());
        assert!(
            db.grant_member("owner-key", "alice".into(), &another)
                .is_err()
        );
        let runner = |byte: &str| crate::runner_registration::Register {
            name: "local".into(),
            bearer: format!("sk-shn-{}", byte.repeat(32)),
        };
        let member_runner = db.register_runner(&member_key, runner("ef")).unwrap();
        let owner_runner = db.register_runner("owner-key", runner("fe")).unwrap();
        assert_ne!(member_runner.id, owner_runner.id);
        assert!(matches!(
            db.runner_pickup("owner-key", member_runner.id),
            Err(Error::Missing)
        ));
        assert!(matches!(
            db.runner_pickup(&member_key, owner_runner.id),
            Err(Error::Missing)
        ));
        assert_eq!(db.list_runners(&member_key).unwrap().len(), 1);
        assert_eq!(db.list_runners("owner-key").unwrap().len(), 1);
        assert!(
            !db.revoke_member("owner-key", "alice".into())
                .unwrap()
                .active
        );
        assert!(
            !db.revoke_member("owner-key", "alice".into())
                .unwrap()
                .active
        );
        assert!(db.list_runners(&member_key).is_err());
        assert!(runner_registry::active_user(&db.db, member_runner.id).is_err());
        assert_eq!(
            runner_registry::active_user(&db.db, owner_runner.id).unwrap(),
            "user"
        );
        verify(&db.db).unwrap();
    }

    #[test]
    fn consent_edits_are_personal_and_replay_is_bound_to_the_user() {
        let keys = Keys::server(&"a5".repeat(32), "owner-key").unwrap();
        let mut store = Store::open(Path::new(":memory:"), keys, None).unwrap();
        let member = format!("sk-shu-{}", "bc".repeat(32));
        let proof = hex::encode(fingerprint(&member).unwrap());
        store
            .grant_member("owner-key", "alice".into(), &proof)
            .unwrap();
        let issue = store
            .create_with_references(
                agent_work::PROJECT,
                CreateIssue {
                    workflow_id: None,
                    request_id: Uuid::new_v4(),
                    title: "consent fixture".into(),
                    description: None,
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    parent: None,
                    duplicate_of: None,
                },
                "user",
            )
            .unwrap()
            .issue_id
            .to_string();
        let update = |store: &mut Store, key, allowed, base_version| {
            store.set_issue_consent(
                key,
                None,
                issue.as_str(),
                crate::issue_consent::SetConsent {
                    base_version,
                    allowed,
                },
            )
        };
        assert!(
            store
                .issue_consent("owner-key", None, issue.as_str())
                .unwrap()
                .allowed
        );
        assert!(
            !store
                .issue_consent(&member, None, issue.as_str())
                .unwrap()
                .allowed
        );
        assert_eq!(update(&mut store, &member, true, 1).unwrap().version, 2);
        assert_eq!(update(&mut store, &member, true, 1).unwrap().version, 2);
        assert!(matches!(
            update(&mut store, "owner-key", true, 1),
            Err(Error::Conflict(_))
        ));
        assert!(!update(&mut store, &member, false, 2).unwrap().allowed);
        assert!(
            store
                .issue_consent("owner-key", None, issue.as_str())
                .unwrap()
                .allowed
        );
        verify(&store.db).unwrap();
        store.db.execute(
            "INSERT INTO issue_runner_opt_ins(issue_id,user_id,project_id,workflow_id,state_id,issue_number)
             SELECT id,'alice',project_id,workflow_id,workflow_state,number FROM issues WHERE id=?",
             [issue.as_str()],
        ).unwrap();
        assert!(
            verify(&store.db)
                .unwrap_err()
                .to_string()
                .contains("recorded history")
        );
    }

    #[test]
    fn direct_credential_recognizes_only_active_users_not_their_fingerprints() {
        let mut db = schema_reference().unwrap();
        let keys = Keys::server(&"aa".repeat(32), "owner-key").unwrap();
        let member = format!("sk-shu-{}", "bc".repeat(32));
        let proof = fingerprint(&member).unwrap();
        let tx = db.transaction().unwrap();
        tx.execute(
            "INSERT INTO activity(kind,actor,member_id) VALUES ('member_granted','user','alice')",
            [],
        )
        .unwrap();
        tx.execute("INSERT INTO instance_users(id,active,grant_sequence) VALUES ('alice',1,last_insert_rowid())", []).unwrap();
        tx.execute(
            "INSERT INTO member_credentials(locator,seed_id,user_id) VALUES (?,?,'alice')",
            params![keys.member_locator(&proof).as_ref(), keys.fingerprint()],
        )
        .unwrap();
        tx.commit().unwrap();

        assert_eq!(
            direct_principal(&db, &keys, "owner-key").unwrap().id(),
            "user"
        );
        assert_eq!(direct_principal(&db, &keys, &member).unwrap().id(), "alice");
        assert!(matches!(
            direct_principal(&db, &keys, &hex::encode(proof)),
            Err(Error::Unauthorized)
        ));
        let prefixed_proof = format!("sk-shu-{}", hex::encode(proof));
        assert!(matches!(
            direct_principal(&db, &keys, &prefixed_proof),
            Err(Error::Unauthorized)
        ));

        let tx = db.transaction().unwrap();
        tx.execute(
            "INSERT INTO activity(kind,actor,member_id) VALUES ('member_revoked','user','alice')",
            [],
        )
        .unwrap();
        tx.execute("UPDATE instance_users SET active=0,revoke_sequence=last_insert_rowid() WHERE id='alice'", []).unwrap();
        tx.commit().unwrap();
        assert!(matches!(
            direct_principal(&db, &keys, &member),
            Err(Error::Unauthorized)
        ));
    }
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct Member {
    id: String,
    active: bool,
}

impl Store {
    pub(crate) fn list_members(&self, key: &str) -> Result<Vec<Member>> {
        execution_access::require_owner(&self.db, &self.keys, key)?;
        let mut query = self.db.prepare(
            "SELECT id,active FROM instance_users WHERE grant_sequence IS NOT NULL ORDER BY id",
        )?;
        Ok(query
            .query_map([], |row| {
                Ok(Member {
                    id: row.get(0)?,
                    active: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub(crate) fn grant_member(&mut self, key: &str, id: String, proof: &str) -> Result<Member> {
        if !valid_member_id(&id) {
            return Err(Error::Invalid("invalid member ID"));
        }
        let proof = hex::decode(proof)
            .ok()
            .and_then(|proof| <[u8; 32]>::try_from(proof).ok())
            .ok_or(Error::Invalid("invalid member fingerprint"))?;
        if self.keys.bootstrap_fingerprint(&proof) {
            return Err(Error::Conflict(
                "bootstrap key cannot be enrolled as a member key",
            ));
        }
        let locator = self.keys.member_locator(&proof);
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        execution_access::require_owner(&tx, &self.keys, key)?;
        restore::allow_work(&tx)?;
        let in_deployment = crate::deployment::attached(&tx)?;
        if in_deployment {
            id.parse::<crate::deployment::UserId>()
                .map_err(|_| Error::Invalid("invalid deployment user ID"))?;
            if tx.query_row(
                "SELECT owner_id=? FROM deployment_instance_binding WHERE singleton=1",
                [&id],
                |row| row.get::<_, bool>(0),
            )? {
                return Err(Error::Conflict(
                    "the instance owner does not need a membership grant",
                ));
            }
            let canonical: Option<String> = tx.query_row(
                "SELECT user_id FROM registry.deployment_user_credentials WHERE locator=? AND retired=0",
                [locator.as_ref()],
                |row| row.get(0),
            ).optional()?;
            if let Some(canonical) = canonical {
                if canonical != id {
                    return Err(Error::Conflict(
                        "deployment credential belongs to a different user",
                    ));
                }
            } else {
                let registered: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM registry.deployment_users WHERE id=?)",
                    [&id],
                    |row| row.get(0),
                )?;
                if registered {
                    return Err(Error::Conflict(
                        "deployment user already registered with a different key",
                    ));
                }
                tx.execute("INSERT INTO registry.deployment_users(id) VALUES(?)", [&id])?;
                tx.execute(
                    "INSERT INTO registry.deployment_user_credentials(locator,user_id,name,generation,retired)
                     VALUES (?,?,'default',1,0)",
                    params![locator.as_ref(), id],
                )?;
            }
        }
        let already: Option<(bool, bool)> = tx
            .query_row(
                "SELECT u.active,c.locator=?2 AND c.retired=0 FROM instance_users u
             JOIN member_credentials c ON c.user_id=u.id AND c.name='default' AND c.generation=1 WHERE u.id=?1",
                params![id, locator.as_ref()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if already.is_some_and(|(active, same_key)| active && (same_key || in_deployment)) {
            return Ok(Member { id, active: true });
        }
        let used: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM member_credentials WHERE locator=?)",
            [locator.as_ref()],
            |r| r.get(0),
        )?;
        if already.is_some() || used {
            return Err(Error::Conflict(
                "member ID or credential is already registered",
            ));
        }
        tx.execute(
            "INSERT INTO activity(kind,actor,member_id) VALUES('member_granted','user',?)",
            [&id],
        )?;
        tx.execute(
            "INSERT INTO instance_users(id,active,grant_sequence) VALUES (?,1,last_insert_rowid())",
            [&id],
        )?;
        tx.execute(
            "INSERT INTO member_credentials(locator,seed_id,user_id) VALUES(?,?,?)",
            params![locator.as_ref(), self.keys.fingerprint(), id],
        )?;
        if in_deployment {
            tx.execute(
                "INSERT INTO registry.deployment_memberships(instance,user_id,active)
                 SELECT instance_id,?1,1 FROM deployment_instance_binding WHERE singleton=1",
                [&id],
            )?;
        }
        tx.commit()?;
        Ok(Member { id, active: true })
    }

    pub(crate) fn revoke_member(&mut self, key: &str, id: String) -> Result<Member> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        execution_access::require_owner(&tx, &self.keys, key)?;
        // A held restore can have older membership; let the owner tighten it before activation.
        let active: bool = tx
            .query_row(
                "SELECT active FROM instance_users WHERE id=? AND grant_sequence IS NOT NULL",
                [&id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        if !active {
            return Ok(Member { id, active: false });
        }
        tx.execute(
            "INSERT INTO activity(kind,actor,member_id) VALUES('member_revoked','user',?)",
            [&id],
        )?;
        tx.execute(
            "UPDATE instance_users SET active=0,revoke_sequence=last_insert_rowid() WHERE id=?",
            [&id],
        )?;
        if crate::deployment::attached(&tx)? {
            let updated = tx.execute(
                "UPDATE registry.deployment_memberships SET active=0 WHERE user_id=?
                AND instance=(SELECT instance_id FROM deployment_instance_binding WHERE singleton=1)",
                [&id],
            )?;
            if updated != 1 {
                return Err(Error::Conflict(
                    "deployment membership does not match instance",
                ));
            }
        }
        let runners = tx
            .prepare("SELECT id FROM runners WHERE owner=?")?
            .query_map([&id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let runs = tx
            .prepare(
                "SELECT a.id FROM runs a JOIN runners r ON r.id=a.runner
             WHERE r.owner=? AND a.issue_id IS NULL AND a.finish IS NULL AND a.recovery IS NULL",
            )?
            .query_map([&id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for run in runs {
            agent_controls::cancel_active_run(&tx, &run, "user")?;
        }
        let runners = runners
            .iter()
            .map(|id| parse_id(id))
            .collect::<Result<Vec<_>>>()?;
        let now = (self.clock)();
        for runner in &runners {
            runner_activity::disconnect(&tx, *runner, now)?;
        }
        tx.commit()?;
        for runner in runners {
            Arc::make_mut(&mut self.connections).remove(&runner);
        }
        self.dispatch_changed = true;
        Ok(Member { id, active: false })
    }
}

fn valid_member_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && Uuid::parse_str(id).is_err()
        && !matches!(id, "user" | "server" | "tracer")
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let mut members = db.prepare("SELECT id FROM instance_users WHERE id<>'user'")?;
    let mut rows = members.query([])?;
    while let Some(row) = rows.next()? {
        anyhow::ensure!(
            valid_member_id(&row.get::<_, String>(0)?),
            "invalid persisted member ID"
        );
    }

    // Workflow event attribution has a distinct diagnostic so corrupt activity
    // remains distinguishable from consent or credential corruption.
    super::instance_configuration::verify(db)?;
    let workflow_writers_valid: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM activity a LEFT JOIN instance_users u ON a.actor=u.id
            WHERE (a.kind='workflow_definition_retired'
                   OR (a.kind='workflow_definition_published' AND a.actor<>'server'))
              AND NOT EXISTS(SELECT 1 FROM external_instance_config_audit m
                             WHERE m.sequence=a.sequence AND m.policy_revision IS NULL)
              AND (u.id IS NULL OR (u.id<>'user' AND
                   (u.grant_sequence>=a.sequence OR u.revoke_sequence<=a.sequence)))
        )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        workflow_writers_valid,
        "missing or inconsistent workflow activity provenance"
    );

    verify_external_creation(db)?;
    super::proposals::verify_external_reviews(db)?;
    // Check every metadata witness before exempting it from direct-member attribution.
    super::issue_metadata::verify(db)?;
    super::project_graph::verify(db)?;
    member_keys::verify(db)?;
    let valid = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM instance_users WHERE id='user' AND active=1)
         AND NOT EXISTS(
            SELECT 1 FROM instance_users u
            LEFT JOIN member_credentials c ON c.user_id=u.id AND c.name='default' AND c.generation=1
            LEFT JOIN activity g ON g.sequence=u.grant_sequence
            LEFT JOIN activity r ON r.sequence=u.revoke_sequence
            WHERE u.id<>'user' AND (c.locator IS NULL
               OR g.kind IS NOT 'member_granted' OR g.member_id IS NOT u.id
               OR (u.revoke_sequence IS NOT NULL
                   AND (r.kind IS NOT 'member_revoked' OR r.member_id IS NOT u.id)))
         ) AND NOT EXISTS(
            SELECT 1 FROM activity a LEFT JOIN instance_users u ON u.id=a.member_id
            WHERE (a.kind='member_granted' AND u.grant_sequence IS NOT a.sequence)
               OR (a.kind='member_revoked' AND u.revoke_sequence IS NOT a.sequence)
         ) AND NOT EXISTS(
            SELECT 1 FROM activity a LEFT JOIN instance_users u ON a.actor=u.id
            LEFT JOIN issues i ON i.id=a.issue_id
            LEFT JOIN external_issue_metadata_audit metadata ON metadata.sequence=a.sequence
            LEFT JOIN external_issue_graph_audit graph ON graph.sequence=a.sequence
            WHERE (a.kind='issue_created' AND i.create_integration IS NULL
                   OR a.kind IN ('issue_runner_opted_in','issue_runner_opted_out')
                   OR (a.kind IN ('issue_manually_parked','issue_manual_park_cleared','issue_retry_resumed')
                       AND graph.sequence IS NULL)
                   OR (a.kind IN ('issue_edited','issue_labels_added','issue_labels_removed')
                       AND metadata.sequence IS NULL))
              AND (u.id IS NULL OR a.issue_id IS NULL OR a.run_id IS NOT NULL
                   OR (u.id<>'user' AND (u.grant_sequence>=a.sequence OR u.revoke_sequence<=a.sequence))
                   OR (a.kind='issue_created' AND a.actor IS NOT i.create_actor))
         ) AND NOT EXISTS(
            SELECT 1 FROM activity a LEFT JOIN instance_users u ON a.actor=u.id
            WHERE (a.kind IN ('project_pickup_paused','project_pickup_resumed',
                              'project_default_workflow_changed','project_archived','project_unarchived')
                   OR (a.kind='project_created' AND a.actor<>'server'))
              AND (u.id IS NULL OR (u.id<>'user' AND
                   (u.grant_sequence>=a.sequence OR u.revoke_sequence<=a.sequence)))
         ) AND NOT EXISTS(
            SELECT 1 FROM activity a LEFT JOIN instance_users u ON a.actor=u.id
            LEFT JOIN proposals p ON p.child=a.issue_id
            WHERE a.kind IN ('proposal_approved','proposal_rejected')
              AND p.review_integration IS NULL
              AND (u.id IS NULL OR p.reviewer IS NOT a.actor
                   OR p.decision IS NOT CASE a.kind WHEN 'proposal_approved' THEN 'approved' ELSE 'rejected' END
                   OR (u.id<>'user' AND (u.grant_sequence>=a.sequence OR u.revoke_sequence<=a.sequence)))
         ) AND NOT EXISTS(
            SELECT 1 FROM issue_runner_opt_ins o LEFT JOIN issues i ON i.id=o.issue_id
            WHERE i.id IS NULL OR (i.project_id,i.workflow_id,i.workflow_state,i.number,i.pickup_since)
                                IS NOT (o.project_id,o.workflow_id,o.state_id,o.issue_number,o.pickup_since)
         )",
        [],
        |r| r.get::<_, bool>(0),
    )?;
    anyhow::ensure!(valid, "inconsistent membership or runner consent history");
    let consent_valid: bool = db.query_row(
        "WITH affected(issue,user) AS (
           SELECT id,initial_runner_user FROM issues WHERE initial_runner_user IS NOT NULL
           UNION SELECT issue_id,actor FROM activity
             WHERE kind IN ('issue_runner_opted_in','issue_runner_opted_out')
           UNION SELECT issue_id,user_id FROM issue_runner_opt_ins
         )
         SELECT NOT EXISTS(
           SELECT 1 FROM affected a JOIN issues i ON i.id=a.issue
           WHERE EXISTS(SELECT 1 FROM issue_runner_opt_ins o
                        WHERE o.issue_id=a.issue AND o.user_id=a.user) IS NOT coalesce((
             SELECT history.kind='issue_runner_opted_in' FROM activity history
             WHERE history.issue_id=a.issue AND history.actor=a.user
               AND history.kind IN ('issue_runner_opted_in','issue_runner_opted_out')
             ORDER BY history.sequence DESC LIMIT 1
           ), i.initial_runner_user IS a.user)
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(
        consent_valid,
        "runner consent does not match its recorded history"
    );
    Ok(())
}

fn verify_external_creation(db: &Connection) -> anyhow::Result<()> {
    let valid: bool = db.query_row(
        "WITH integration_creates AS (
             SELECT id,workflow_state,create_integration,project_id,initial_runner_user,
                    CASE WHEN json_valid(initial_links) THEN initial_links ELSE 'null' END AS intent
             FROM issues WHERE create_integration IS NOT NULL
         )
         SELECT NOT EXISTS (
             SELECT 1 FROM integration_creates i
             LEFT JOIN external_issue_create_audit audit ON audit.issue_id=i.id
             LEFT JOIN activity a ON a.sequence=audit.sequence
             LEFT JOIN integration_key actor ON actor.id=i.create_integration
             LEFT JOIN integration_key_history key ON key.credential_id=audit.credential_id
             LEFT JOIN external_project_grants g ON g.grant_id=audit.grant_id
             LEFT JOIN workflow_states initial_state
               ON (initial_state.revision,initial_state.id)=(a.definition_revision,a.workflow_state)
             LEFT JOIN workflow_definitions graph ON graph.revision=a.definition_revision
             LEFT JOIN workflow_heads head ON head.id=graph.workflow_id
             WHERE (
               i.workflow_state IS NULL
               OR EXISTS (SELECT 1 FROM proposals p WHERE p.child=i.id)
               OR EXISTS (SELECT 1 FROM activity origin
                          WHERE origin.issue_id=i.id AND origin.kind='issue_proposed')
               OR a.kind IS NOT 'issue_created' OR a.issue_id IS NOT i.id OR a.issue_version IS NOT 1
               OR a.run_id IS NOT NULL OR a.claim_id IS NOT NULL OR a.route_actor IS NOT NULL
               OR a.actor IS NOT ('external:'||actor.actor)
               OR a.workflow_state IS NOT graph.initial OR initial_state.kind IS NULL
               OR head.id IS NULL OR head.retired_sequence<=a.sequence
               OR json_type(i.intent) IS NOT 'array'
               OR json_array_length(i.intent) NOT IN (3,4)
               OR (json_array_length(i.intent)=4 AND json_type(i.intent,'$[3]') IS NOT 'text')
               OR json_type(i.intent,'$[0]') IS NOT 'array'
               OR json_type(i.intent,'$[1]') IS NOT 'array'
               OR coalesce(json_type(i.intent,'$[2]'),'missing') NOT IN ('null','text')
               OR graph.workflow_id IS NOT CASE
                   WHEN json_type(i.intent,'$[3]')='text' THEN json_extract(i.intent,'$[3]')
                   WHEN json_array_length(i.intent)=3 THEN (
                       SELECT selected.workflow_id FROM activity setting
                       JOIN workflow_definitions selected ON selected.revision=setting.definition_revision
                       WHERE setting.project_id=i.project_id
                         AND setting.project_default_workflow_revision IS NOT NULL
                         AND setting.sequence<a.sequence
                       ORDER BY setting.sequence DESC LIMIT 1
                   )
                   ELSE NULL
               END
               OR graph.revision IS NOT (
                   SELECT published.revision FROM activity publication
                   JOIN workflow_definitions published ON published.revision=publication.definition_revision
                   WHERE publication.kind='workflow_definition_published'
                     AND published.workflow_id=graph.workflow_id AND publication.sequence<a.sequence
                   ORDER BY publication.sequence DESC LIMIT 1
               )
               OR key.integration_id IS NOT actor.id OR g.integration_id IS NOT actor.id
               OR g.create_issue IS NOT 1 OR key.sequence>=a.sequence OR g.sequence>=a.sequence
               OR EXISTS (
                   SELECT 1 FROM integration_key_history changed
                   WHERE changed.integration_id=actor.id AND changed.sequence>key.sequence AND changed.sequence<a.sequence
               )
               OR EXISTS (
                   SELECT 1 FROM external_project_grants changed
                   WHERE changed.integration_id=actor.id AND changed.sequence>g.sequence AND changed.sequence<a.sequence
               )
               OR NOT EXISTS (
                   SELECT 1 FROM activity created
                   WHERE created.project_id=i.project_id AND created.kind='project_created'
                     AND created.sequence<a.sequence
               )
               OR NOT (g.scope='all' OR (g.scope='selected' AND EXISTS (
                   SELECT 1 FROM external_project_grant_members allowed
                   WHERE allowed.grant_id=g.grant_id AND allowed.project_id=i.project_id
               )))
               OR (SELECT count(*) FROM activity origin
                   WHERE origin.issue_id=i.id AND origin.kind='issue_created')<>1
               OR i.initial_runner_user IS NOT CASE WHEN initial_state.kind='terminal' OR EXISTS (
                     SELECT 1 FROM instance_users shared WHERE shared.grant_sequence<a.sequence
                   ) THEN NULL ELSE 'user' END
             )
         ) AND NOT EXISTS (
             SELECT 1 FROM external_issue_create_audit audit JOIN issues i ON i.id=audit.issue_id
             WHERE i.create_integration IS NULL
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(valid, "inconsistent integration issue creation");
    Ok(())
}

pub(super) fn verify_seed(db: &Connection, keys: &Keys) -> anyhow::Result<()> {
    let mismatched: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM member_credentials WHERE seed_id<>?)",
        [keys.fingerprint()],
        |r| r.get(0),
    )?;
    anyhow::ensure!(
        !mismatched,
        "server seed must match registered member credentials"
    );
    Ok(())
}

pub(super) fn require_run_consent(tx: &Transaction<'_>, run: &str, issue: &str) -> Result<()> {
    let consent: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM runs a JOIN runners r ON r.id=a.runner
            JOIN instance_users u ON u.id=r.owner AND u.active=1
            WHERE a.id=?1 AND (
                (u.id='user' AND NOT EXISTS(SELECT 1 FROM instance_users WHERE grant_sequence IS NOT NULL))
                OR EXISTS(SELECT 1 FROM issue_runner_opt_ins o WHERE o.issue_id=?2 AND o.user_id=u.id)
            )
        )",
        params![run,issue], |r| r.get(0)
    )?;
    if !consent {
        return Err(Error::Unauthorized);
    }
    Ok(())
}

pub(super) fn runner_consent_user(db: &Connection, runner: Uuid) -> Result<Option<String>> {
    let user = runner_registry::active_user(db, runner)?;
    Ok(ever_shared(db)?.then_some(user))
}

fn consent_state(
    db: &Connection,
    issue: &str,
    user: &str,
) -> Result<crate::issue_consent::Consent> {
    let version = comments::issue_version(db, issue)?;
    let allowed = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM issue_runner_opt_ins WHERE issue_id=? AND user_id=?)",
        params![issue, user],
        |row| row.get(0),
    )?;
    Ok(crate::issue_consent::Consent { version, allowed })
}

fn consent_kind(allowed: bool) -> &'static str {
    if allowed {
        "issue_runner_opted_in"
    } else {
        "issue_runner_opted_out"
    }
}

impl Store {
    pub(crate) fn issue_consent<'a>(
        &self,
        key: &str,
        project: Option<&str>,
        reference: impl Into<issues::OwnerIssueOperand<'a>>,
    ) -> Result<crate::issue_consent::Consent> {
        let owner = direct_principal(&self.db, &self.keys, key)?;
        let issue = reference.into().resolve(&self.db, project)?;
        consent_state(&self.db, &issue, owner.id())
    }

    pub(crate) fn set_issue_consent<'a>(
        &mut self,
        key: &str,
        project: Option<&str>,
        reference: impl Into<issues::OwnerIssueOperand<'a>>,
        change: crate::issue_consent::SetConsent,
    ) -> Result<crate::issue_consent::Consent> {
        if change.base_version < 1 {
            return Err(Error::Invalid("expected a positive issue version"));
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let owner = direct_principal(&tx, &self.keys, key)?;
        let user = owner.id();
        let issue = reference.into().resolve(&tx, project)?;
        let current = consent_state(&tx, &issue, user)?;
        let new_version = change.base_version.checked_add(1);
        let kind = consent_kind(change.allowed);
        if current.allowed == change.allowed && Some(current.version) == new_version {
            let replayed: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM activity
                    WHERE issue_id=? AND issue_version=? AND kind=? AND actor=?)",
                params![issue, current.version, kind, user],
                |r| r.get(0),
            )?;
            if replayed {
                return Ok(current);
            }
        }
        if current.version != change.base_version {
            return Err(Error::Conflict("stale issue version"));
        }
        if current.allowed == change.allowed {
            return Ok(current);
        }
        if !ever_shared(&tx)? {
            return Err(Error::Conflict(
                "use issue park or resume on a never-shared instance",
            ));
        }
        restore::allow_work(&tx)?;
        let scoped_project: String =
            tx.query_row("SELECT project_id FROM issues WHERE id=?", [&issue], |r| {
                r.get(0)
            })?;
        project_archive::allow_write(&tx, &scoped_project)?;
        if change.allowed {
            tx.execute(
                "INSERT INTO issue_runner_opt_ins(issue_id,user_id,project_id,workflow_id,state_id,issue_number)
                 SELECT id,?2,project_id,workflow_id,workflow_state,number FROM issues WHERE id=?1",
                params![issue,user],
            )?;
        } else {
            tx.execute(
                "DELETE FROM issue_runner_opt_ins WHERE issue_id=? AND user_id=?",
                params![issue, user],
            )?;
        }
        let version = new_version.ok_or(Error::Conflict("issue version exhausted"))?;
        preserve_route_version(&tx, &issue, version)?;
        tx.execute(
            "UPDATE issues SET version=? WHERE id=?",
            params![version, issue],
        )?;
        if !change.allowed {
            let claim: Option<String> = tx.query_row(
                "SELECT c.id FROM claims c JOIN runs a ON a.id=c.run_id JOIN runners r ON r.id=a.runner
                 WHERE c.issue_id=? AND c.outcome IS NULL AND r.owner=?",
                params![issue,user], |r| r.get(0)
            ).optional()?;
            if let Some(claim) = claim {
                agent_controls::revoke_as(&tx, &claim, user)?;
            }
        }
        event(&tx, kind, user, &issue, None)?;
        tx.commit()?;
        self.dispatch_changed = true;
        Ok(crate::issue_consent::Consent {
            version,
            allowed: change.allowed,
        })
    }
}

fn ever_shared(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM instance_users WHERE grant_sequence IS NOT NULL)",
        [],
        |row| row.get(0),
    )?)
}

#[test]
fn verify_rejects_inconsistent_personal_pickup_age() -> anyhow::Result<()> {
    let fixture = super::recovery_tests::Fixture::new();
    let mut store = fixture.open();
    let user = "test-user";
    let issue = super::recovery_tests::issue(&mut store);
    let key = format!("sk-shu-{}", "cd".repeat(32));
    let proof = hex::encode(fingerprint(&key).unwrap());
    store.grant_member(user, "member".into(), &proof)?;
    let consent = store.issue_consent(&key, Some(agent_work::PROJECT), issue)?;
    store.set_issue_consent(
        &key,
        Some(agent_work::PROJECT),
        issue,
        crate::issue_consent::SetConsent {
            base_version: consent.version,
            allowed: true,
        },
    )?;
    verify(&store.db)?;
    store.db.execute(
        "UPDATE issue_runner_opt_ins SET pickup_since=pickup_since+1 WHERE issue_id=?",
        [issue.to_string()],
    )?;
    assert!(verify(&store.db).is_err());
    Ok(())
}
