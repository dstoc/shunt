use super::*;
use shunt::activity::IssueQuery;

/// Limit work under the store lock even when a page contains only filtered activity.
const PAGE_ROWS: i64 = 64;

pub struct Subscription {
    pub(crate) principal: integration_keys::Principal,
    query: IssueQuery,
    pub high_water: i64,
    pub issue: Option<WorkflowView>,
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

pub(super) fn record_instance_event(tx: &Transaction<'_>, kind: &str, actor: &str) -> Result<i64> {
    tx.execute(
        "INSERT INTO activity(kind, actor) VALUES(?1, ?2)",
        params![kind, actor],
    )?;
    Ok(tx.last_insert_rowid())
}

impl Store {
    pub fn open_activity(&mut self, key: &str, query: IssueQuery) -> Result<Subscription> {
        let tx = self.db.transaction()?;
        let principal =
            integration_keys::authorize(&tx, &self.keys, integration_keys::Proof::Bearer(key))?;
        let issue_id = query.issue_id.to_string();
        issues::require_project_issue(&tx, agent_work::PROJECT, &issue_id)?;
        let mut view = transitions::workflow(&tx, &issue_id, shunt::workflow::Actor::External)?;
        if project_archive::archived(&tx, agent_work::PROJECT)? {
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
            issue,
        })
    }

    pub(crate) fn activity_page_end(&self, after: i64, ceiling: Option<i64>) -> Result<i64> {
        let upper = match ceiling {
            Some(sequence) => sequence,
            None => high_water(&self.db)?,
        };
        Ok(self
            .db
            .query_row(
                "SELECT sequence FROM activity WHERE sequence>? AND sequence<=?
             ORDER BY sequence LIMIT 1 OFFSET ?",
                params![after, upper, PAGE_ROWS - 1],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(upper))
    }

    pub fn activity_page(
        &self,
        subscription: &Subscription,
        after: i64,
        ceiling: Option<i64>,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<Page> {
        self.check_integration_subscription(subscription.principal)?;
        let query = &subscription.query;
        let through = self.activity_page_end(after, ceiling)?;
        if through == after {
            return Ok(Page {
                through,
                events: Vec::new(),
            });
        }
        let mut stmt = self.db.prepare(
            "SELECT a.sequence,a.timestamp,a.kind,a.issue_id,
                    CASE WHEN a.kind='issue_proposed' OR private_run.id IS NOT NULL THEN 'run' ELSE a.actor END,
                    CASE WHEN a.kind='issue_proposed' OR private_run.id IS NOT NULL THEN NULL ELSE a.run_id END,
                    a.workflow_state,a.issue_version,a.action,a.from_state,a.from_entry_version,a.workflow_revision,
                    CASE WHEN a.kind<>'issue_proposed' AND private_run.id IS NULL
                              AND claimed.issue_id=a.issue_id AND claimed.run_id=a.run_id THEN a.claim_id END
             FROM activity a LEFT JOIN claims claimed ON claimed.id=a.claim_id
             LEFT JOIN runs private_run
             ON a.actor=a.run_id AND private_run.id=a.run_id AND (
                 a.kind IN ('comment_added','artifact_published')
                 OR (a.kind IN ('blocking_relations_added','blocking_relations_removed','duplicate_changed')
                     AND coalesce(private_run.issue_id,claimed.issue_id)<>a.issue_id)
             )
             WHERE a.sequence>?1 AND a.sequence<=?2 AND a.issue_id=?3
             AND (?4 IS NULL OR a.timestamp>=?4) AND (?5 IS NULL OR a.timestamp<?5)
             UNION ALL
             SELECT a.sequence,a.timestamp,r.kind,r.issue_id,
                    CASE WHEN a.run_id=a.actor AND r.run_id IS NOT a.run_id THEN 'run' ELSE a.actor END,
                    r.run_id,r.workflow_state,r.issue_version,NULL,NULL,NULL,NULL,NULL
             FROM activity_related r JOIN activity a ON a.sequence=r.sequence
               AND (a.issue_id IS NOT NULL OR (a.kind='project_unarchived' AND r.kind=a.kind))
             WHERE r.sequence>?1 AND r.sequence<=?2 AND r.issue_id=?3
             AND (?4 IS NULL OR a.timestamp>=?4) AND (?5 IS NULL OR a.timestamp<?5)
             ORDER BY sequence",
        )?;
        let mut rows = stmt.query(params![
            after,
            through,
            query.issue_id.to_string(),
            since,
            until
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
        assert!(matches!(
            store.open_activity("test-user", query(local)),
            Err(Error::Unauthorized)
        ));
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
        let issue_id = store
            .create(
                "user",
                None,
                CreateIssue {
                    workflow_revision: None,
                    request_id: Uuid::new_v4(),
                    task: "fixture".into(),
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
