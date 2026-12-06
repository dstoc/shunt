use super::*;
use shunt::activity::IssueQuery;

/// Limit work under the store lock even when a page contains only filtered activity.
const PAGE_ROWS: i64 = 64;

pub struct Subscription {
    principal: FeedPrincipal,
    query: IssueQuery,
    pub high_water: i64,
    pub(crate) replay_floor: i64,
    pub issue: Option<WorkflowView>,
}

enum FeedPrincipal {
    Owner {
        locator: Option<Vec<u8>>,
    },
    Member {
        id: String,
        locator: Vec<u8>,
    },
    Integration {
        principal: integration_keys::Principal,
        grant_id: Uuid,
    },
}

pub struct Page {
    pub through: i64,
    pub events: Vec<IssueActivity>,
}

pub(crate) fn high_water(db: &Connection) -> Result<i64> {
    Ok(
        db.query_row("SELECT coalesce(max(sequence),0) FROM activity", [], |r| {
            r.get(0)
        })?,
    )
}

pub(super) fn page_end(db: &Connection, after: i64, ceiling: Option<i64>) -> Result<i64> {
    let upper = match ceiling {
        Some(sequence) => sequence,
        None => high_water(db)?,
    };
    Ok(db
        .query_row(
            "SELECT sequence FROM activity WHERE sequence>? AND sequence<=?
             ORDER BY sequence LIMIT 1 OFFSET ?",
            params![after, upper, PAGE_ROWS - 1],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(upper))
}

pub(super) fn record_instance_event(tx: &Transaction<'_>, kind: &str, actor: &str) -> Result<i64> {
    tx.execute(
        "INSERT INTO activity(kind, actor) VALUES(?1, ?2)",
        params![kind, actor],
    )?;
    Ok(tx.last_insert_rowid())
}

enum IssueSelection<'a> {
    Legacy(IssueQuery),
    Direct {
        reference: &'a str,
        state: Option<WorkflowStateId>,
        kind: Option<String>,
    },
}

impl Store {
    pub fn open_activity(&mut self, key: &str, query: IssueQuery) -> Result<Subscription> {
        self.open_issue_activity(key, agent_work::PROJECT, IssueSelection::Legacy(query))
    }

    pub(crate) fn open_direct_issue_activity(
        &mut self,
        key: &str,
        project: &str,
        reference: &str,
        state: Option<WorkflowStateId>,
        kind: Option<String>,
    ) -> Result<Subscription> {
        self.open_issue_activity(
            key,
            project,
            IssueSelection::Direct {
                reference,
                state,
                kind,
            },
        )
    }

    fn open_issue_activity(
        &mut self,
        key: &str,
        project: &str,
        selection: IssueSelection<'_>,
    ) -> Result<Subscription> {
        let tx = self.db.transaction()?;
        let mut replay_floor = 0;
        let principal = if execution_access::is_owner(&tx, &self.keys, key)? {
            let locator = if crate::deployment::attached(&tx)? {
                let proof = execution_access::fingerprint(key).ok_or(Error::Unauthorized)?;
                Some(self.keys.member_locator(&proof).as_ref().to_vec())
            } else {
                None
            };
            FeedPrincipal::Owner { locator }
        } else {
            match member_keys::actor(&tx, &self.keys, key) {
                Ok((id, locator)) => FeedPrincipal::Member { id, locator },
                Err(Error::Unauthorized) if matches!(&selection, IssueSelection::Legacy(_)) => {
                    let principal = integration_keys::authorize(
                        &tx,
                        &self.keys,
                        integration_keys::Proof::Bearer(key),
                    )?;
                    let grant = external_project_grants::project_grant_for(
                        &tx,
                        principal,
                        agent_work::PROJECT,
                    )?
                    .ok_or(Error::Unauthorized)?;
                    replay_floor = grant.replay_floor;
                    FeedPrincipal::Integration {
                        principal,
                        grant_id: grant.grant.grant_id,
                    }
                }
                Err(error) => return Err(error),
            }
        };
        let query = match selection {
            IssueSelection::Legacy(query) => {
                issues::require_project_issue(&tx, project, &query.issue_id.to_string())?;
                query
            }
            IssueSelection::Direct {
                reference,
                state,
                kind,
            } => IssueQuery {
                issue_id: issues::resolve_project_path_issue(&tx, project, reference)?,
                state,
                kind,
            },
        };
        let issue_id = query.issue_id.to_string();
        let mut view = match &principal {
            FeedPrincipal::Owner { .. } | FeedPrincipal::Member { .. } => {
                transitions::workflow(&tx, &issue_id, shunt::workflow::Actor::User)?
            }
            FeedPrincipal::Integration { principal, .. } => {
                let actor = integration_keys::actor_name(&tx, principal.integration)?;
                let mut view = transitions::workflow_for_external(&tx, &issue_id, &actor)?;
                if agent_work::actor_route(&tx, query.issue_id, agent_work::PROJECT, &actor)?
                    .is_none()
                {
                    view.available_actions.clear();
                }
                view
            }
        };
        if project_archive::archived(&tx, project)? {
            view.available_actions.clear();
        }
        let high_water = high_water(&tx)?;
        let issue = query
            .matches_snapshot(view.issue_id, view.entry.as_ref().map(|e| &e.state))
            .then_some(view);
        tx.commit()?;
        Ok(Subscription {
            principal,
            query,
            high_water,
            replay_floor,
            issue,
        })
    }

    pub(crate) fn check_issue_subscription(&self, subscription: &Subscription) -> Result<()> {
        match &subscription.principal {
            FeedPrincipal::Integration {
                principal,
                grant_id,
            } => external_project_grants::project_grant_for(
                &self.db,
                *principal,
                agent_work::PROJECT,
            )?
            .filter(|scope| scope.grant.grant_id == *grant_id)
            .map(|_| ())
            .ok_or(Error::Unauthorized),
            FeedPrincipal::Owner { locator } => {
                if let Some(locator) = locator
                    && !execution_access::owner_locator_active(&self.db, locator)?
                {
                    return Err(Error::Unauthorized);
                }
                Ok(())
            }
            FeedPrincipal::Member { id, locator } => {
                if member_keys::active_account(&self.db, locator)? == *id {
                    Ok(())
                } else {
                    Err(Error::Unauthorized)
                }
            }
        }
    }

    pub(crate) fn activity_page_end(&self, after: i64, ceiling: Option<i64>) -> Result<i64> {
        page_end(&self.db, after, ceiling)
    }

    pub fn activity_page(
        &self,
        subscription: &Subscription,
        after: i64,
        ceiling: Option<i64>,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<Page> {
        self.check_issue_subscription(subscription)?;
        let query = &subscription.query;
        let viewer = match &subscription.principal {
            FeedPrincipal::Owner { .. } => Some("user"),
            FeedPrincipal::Member { id, .. } => Some(id.as_str()),
            FeedPrincipal::Integration { .. } => None,
        };
        let through = self.activity_page_end(after, ceiling)?;
        if through == after {
            return Ok(Page {
                through,
                events: Vec::new(),
            });
        }
        let mut stmt = self.db.prepare(
            "SELECT a.sequence,a.timestamp,a.kind,a.issue_id,
                    CASE WHEN a.kind='issue_proposed' OR private_run.id IS NOT NULL
                              OR (?6 IS NOT NULL AND a.actor=a.run_id AND direct_view.runner_user<>?6) THEN 'run' ELSE a.actor END,
                    CASE WHEN a.kind='issue_proposed' OR private_run.id IS NOT NULL
                              OR (?6 IS NOT NULL AND direct_view.runner_user<>?6) THEN NULL ELSE a.run_id END,
                    a.workflow_state,a.issue_version,a.action,a.from_state,a.from_entry_version,a.workflow_revision,
                    CASE WHEN a.kind<>'issue_proposed' AND private_run.id IS NULL
                              AND (?6 IS NULL OR direct_view.runner_user=?6)
                              AND claimed.issue_id=a.issue_id AND claimed.run_id=a.run_id THEN a.claim_id END
             FROM activity a LEFT JOIN claims claimed ON claimed.id=a.claim_id
             LEFT JOIN runs direct_view ON direct_view.id=a.run_id
             LEFT JOIN runs private_run
             ON a.actor=a.run_id AND private_run.id=a.run_id AND (
                 a.kind IN ('comment_added','artifact_published')
                 OR (a.kind IN ('blocking_relations_added','blocking_relations_removed','duplicate_changed')
                     AND coalesce(private_run.issue_id,claimed.issue_id)<>a.issue_id)
             )
             WHERE a.sequence>?1 AND a.sequence<=?2 AND a.issue_id=?3
             AND (a.kind NOT IN ('issue_runner_opted_in','issue_runner_opted_out') OR a.actor IS ?6)
             AND (?4 IS NULL OR a.timestamp>=?4) AND (?5 IS NULL OR a.timestamp<?5)
             UNION ALL
             SELECT a.sequence,a.timestamp,r.kind,r.issue_id,
                    CASE WHEN a.run_id=a.actor AND (r.run_id IS NOT a.run_id
                               OR (?6 IS NOT NULL AND peer_view.runner_user<>?6))
                         THEN 'run' ELSE a.actor END,
                    CASE WHEN ?6 IS NULL OR peer_view.runner_user=?6 THEN r.run_id END,
                    r.workflow_state,r.issue_version,NULL,NULL,NULL,NULL,NULL
             FROM activity_related r JOIN activity a ON a.sequence=r.sequence
               AND (a.issue_id IS NOT NULL OR (a.kind='project_unarchived' AND r.kind=a.kind))
             LEFT JOIN runs peer_view ON peer_view.id=r.run_id
             WHERE r.sequence>?1 AND r.sequence<=?2 AND r.issue_id=?3
             AND (?4 IS NULL OR a.timestamp>=?4) AND (?5 IS NULL OR a.timestamp<?5)
             ORDER BY sequence",
        )?;
        let mut rows = stmt.query(params![
            after,
            through,
            query.issue_id.to_string(),
            since,
            until,
            viewer,
        ])?;
        let mut events = Vec::new();
        while let Some(row) = rows.next()? {
            let issue_id = parse_id(&row.get::<_, String>(3)?)?;
            let kind: String = row.get(2)?;
            let state = row.get::<_, Option<String>>(6)?.map(WorkflowStateId::from);
            let from_state = row.get::<_, Option<String>>(9)?.map(WorkflowStateId::from);
            let membership = query
                .project(issue_id, &kind, from_state.as_ref(), state.as_ref())
                .map_err(|_| Error::InvalidActivity)?;
            if let Some(membership) = membership {
                events.push(IssueActivity {
                    sequence: row.get(0)?,
                    timestamp: row.get(1)?,
                    kind,
                    membership,
                    issue_id,
                    actor: row.get(4)?,
                    run_id: row
                        .get::<_, Option<String>>(5)?
                        .as_deref()
                        .map(parse_id)
                        .transpose()?,
                    claim_id: row
                        .get::<_, Option<String>>(12)?
                        .as_deref()
                        .map(parse_id)
                        .transpose()?,
                    workflow_state: state,
                    issue_version: row.get(7)?,
                    action: row.get(8)?,
                    from_state,
                    from_entry_version: row.get(10)?,
                    workflow_revision: row.get(11)?,
                });
            }
        }
        Ok(Page { through, events })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shunt::activity::Membership;

    #[test]
    fn issue_subscription_requires_the_configured_project() -> anyhow::Result<()> {
        use super::super::recovery_tests::{Fixture, issue};

        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.fixture_grant_default_actor("test-user").unwrap();
        let local = issue(&mut store);
        let sibling = Uuid::new_v4();
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'sibling','sibling',default_workflow_id FROM configured_project JOIN projects USING(id)",
            [],
        )?;
        store.db.execute(
            "INSERT INTO issues(number,id,task,project_id) VALUES(1,?,'fixture','sibling')",
            [sibling.to_string()],
        )?;
        let query = |issue_id| IssueQuery {
            issue_id,
            state: None,
            kind: None,
        };
        for issue_id in [sibling, Uuid::nil()] {
            assert!(matches!(
                store.open_activity("sk-she-test", query(issue_id)),
                Err(Error::Missing)
            ));
        }
        let direct = store.open_activity("test-user", query(local))?;
        assert_eq!(direct.issue.unwrap().issue_id, local);
        let subscription = store.open_activity("sk-she-test", query(local))?;
        assert_eq!(subscription.issue.unwrap().issue_id, local);
        assert_eq!(subscription.high_water, high_water(&store.db)?);
        Ok(())
    }

    #[test]
    fn first_scan_sees_a_commit_between_snapshot_and_tail() -> anyhow::Result<()> {
        let actor = "sk-she-fixture";
        let mut store = Store::open(
            Path::new(":memory:"),
            Keys::new(&"ab".repeat(32), "user", "runner", Some(actor))?,
            String::new(),
            None,
        )?;
        store.fixture_grant_default_actor("user")?;
        let issue_id = store
            .create(
                "user",
                None,
                CreateIssue {
                    workflow_id: None,
                    request_id: Uuid::new_v4(),
                    title: "fixture".into(),
                    description: None,
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )?
            .issue_id;
        let sub = store.open_activity(
            actor,
            IssueQuery {
                issue_id,
                state: Some(WorkflowStateId::IMPLEMENT),
                kind: None,
            },
        )?;
        let snapshot = sub.issue.as_ref().unwrap();
        assert_eq!(
            snapshot.entry.as_ref().unwrap().state,
            WorkflowStateId::IMPLEMENT
        );
        let done = store.external_action(
            issue_id,
            actor,
            "complete",
            TakeAction {
                evidence_versions: vec![],
                base_version: snapshot.version,
            },
        )?;
        let page = store.activity_page(&sub, sub.high_water, None, None, None)?;
        assert_eq!(page.events.len(), 1);
        let exit = &page.events[0];
        assert!(exit.sequence > sub.high_water);
        assert_eq!(exit.sequence, page.through);
        assert_eq!(exit.membership, Membership::Exited);
        assert_eq!(exit.issue_version, Some(done.version));
        Ok(())
    }
}
