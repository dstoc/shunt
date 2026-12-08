//! Persist project controls and read pickup pause by stable project ID.
use super::*;
use crate::project_pause::{ProjectView, SetDefaultWorkflow, SetPickup};
use rusqlite::TransactionBehavior;

pub(super) fn read(db: &Connection, project: &str, pickup_supported: bool) -> Result<ProjectView> {
    Ok(db.query_row(
        "SELECT id,default_workflow_id,pickup_paused,pickup_revision,default_workflow_revision,name,
                archived,archive_revision
         FROM projects WHERE id=?",
        [project],
        |row| {
            Ok(ProjectView {
                name: row.get(5)?,
                project_id: row.get(0)?,
                default_workflow_id: row.get(1)?,
                default_workflow_revision: row.get(4)?,
                agent_pickup_supported: pickup_supported,
                paused: row.get(2)?,
                revision: row.get(3)?,
                archived: row.get(6)?,
                archive_revision: row.get(7)?,
            })
        },
    )?)
}

pub(super) fn paused(db: &Connection, project: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT pickup_paused FROM projects WHERE id=?",
        [project],
        |row| row.get(0),
    )?)
}

pub(super) fn allow_pickup(db: &Connection, project: &str) -> Result<()> {
    if paused(db, project)? {
        return Err(Error::Conflict("project agent pickup is paused"));
    }
    Ok(())
}

impl Store {
    pub(crate) fn project_pickup(&self, key: &str, project: Option<&str>) -> Result<ProjectView> {
        if crate::api_key::Kind::of(key) == Some(crate::api_key::Kind::Integration) {
            let project = project.ok_or(Error::Unauthorized)?;
            let tx = self.db.unchecked_transaction()?;
            external_project_grants::read_project_grant(
                &tx,
                &self.keys,
                key,
                project,
                crate::integration_grant::Capability::ReadProjects,
            )?;
            return read(&tx, project, self.project_supports_pickup(project));
        }
        let (project, _) = self.work_project(key, project)?;
        read(&self.db, project, self.project_supports_pickup(project))
    }

    pub(crate) fn set_project_default_workflow(
        &mut self,
        key: &str,
        project: Option<&str>,
        body: SetDefaultWorkflow,
    ) -> Result<(ProjectView, bool)> {
        let (project, actor) = self.work_project(key, project)?;
        if body.base_revision < 1 {
            return Err(Error::Invalid(
                "expected a positive default workflow revision",
            ));
        }
        let pickup_supported = self.project_supports_pickup(project);
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut control = read(&tx, project, pickup_supported)?;
        let workflow = body.workflow_id.to_string();
        let current = control.default_workflow_revision;
        let next = body.base_revision.checked_add(1);
        if control.default_workflow_id == workflow
            && (current == body.base_revision || Some(current) == next)
        {
            return Ok((control, false));
        }
        if current != body.base_revision {
            return Err(Error::Conflict(
                "stale default workflow revision; inspect the project again",
            ));
        }
        project_archive::allow_write(&tx, project)?;
        restore::allow_work(&tx)?;
        let revision = definitions::workflow_head(&tx, body.workflow_id)?;
        let next = next.ok_or(Error::Conflict("default workflow revision exhausted"))?;
        tx.execute(
            "UPDATE projects SET default_workflow_id=?,default_workflow_revision=? WHERE id=?",
            params![workflow, next, control.project_id],
        )?;
        tx.execute(
            "INSERT INTO activity(kind,actor,project_id,project_default_workflow_revision,definition_revision)
             VALUES('project_default_workflow_changed',?,?,?,?)",
            params![actor.id(),control.project_id, next, revision],
        )?;
        tx.commit()?;
        control.default_workflow_id = workflow;
        control.default_workflow_revision = next;
        Ok((control, true))
    }

    pub(crate) fn set_project_pickup(
        &mut self,
        key: &str,
        project: Option<&str>,
        body: SetPickup,
    ) -> Result<(ProjectView, bool)> {
        let (project, actor) = self.work_project(key, project)?;
        let pickup_supported = self.project_supports_pickup(project);
        set_pickup(&mut self.db, project, pickup_supported, body, actor.id())
    }
}

pub(super) fn set_pickup(
    db: &mut Connection,
    project: &str,
    pickup_supported: bool,
    body: SetPickup,
    actor: &str,
) -> Result<(ProjectView, bool)> {
    if body.base_revision < 1 {
        return Err(Error::Invalid("expected a positive pickup revision"));
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut control = read(&tx, project, pickup_supported)?;
    let next = body.base_revision.checked_add(1);
    // The revision only advances when the flag flips. Its immediate
    // successor with the requested value is the exact achieved change.
    if control.paused == body.paused
        && (control.revision == body.base_revision || Some(control.revision) == next)
    {
        return Ok((control, false));
    }
    if control.revision != body.base_revision {
        return Err(Error::Conflict(
            "stale pickup revision; inspect the project again",
        ));
    }
    project_archive::allow_write(&tx, project)?;
    let next = next.ok_or(Error::Conflict("pickup revision exhausted"))?;
    tx.execute(
        "UPDATE projects SET pickup_paused=?,pickup_revision=? WHERE id=?",
        params![body.paused, next, control.project_id],
    )?;
    let kind = if body.paused {
        "project_pickup_paused"
    } else {
        "project_pickup_resumed"
    };
    tx.execute(
        "INSERT INTO activity(kind,actor,project_id,project_pickup_revision) VALUES(?,?,?,?)",
        params![kind, actor, control.project_id, next],
    )?;
    tx.commit()?;
    control.revision = next;
    control.paused = body.paused;
    Ok((control, true))
}

pub(crate) fn verify_pickup_history(db: &Connection) -> anyhow::Result<()> {
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS (
            SELECT 1 FROM projects p LEFT JOIN activity a ON a.project_id=p.id
                AND a.project_pickup_revision IS NOT NULL
            LEFT JOIN activity creation ON creation.project_id=p.id
                AND creation.project_default_workflow_revision=1 AND creation.kind='project_created'
            LEFT JOIN activity predecessor ON predecessor.project_id=a.project_id
                AND predecessor.project_pickup_revision=a.project_pickup_revision-1
            GROUP BY p.id
            HAVING p.pickup_revision-1<>count(a.sequence)
                OR p.pickup_revision IS NOT coalesce(max(a.project_pickup_revision),1)
                OR p.pickup_paused IS NOT (p.pickup_revision%2=0)
                OR count(*) FILTER (WHERE a.sequence IS NOT NULL AND (
                    a.kind IS NOT CASE a.project_pickup_revision%2
                        WHEN 0 THEN 'project_pickup_paused' ELSE 'project_pickup_resumed' END
                    OR creation.sequence IS NULL OR creation.sequence>=a.sequence
                    OR predecessor.sequence>=a.sequence))<>0
        )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(consistent, "inconsistent project pickup history");
    Ok(())
}

pub(crate) fn verify_default_workflow_history(db: &Connection) -> anyhow::Result<()> {
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS (
            SELECT 1 FROM projects p
            LEFT JOIN activity a ON a.project_id=p.id
                AND a.project_default_workflow_revision IS NOT NULL
            LEFT JOIN workflow_definitions target ON target.revision=a.definition_revision
            LEFT JOIN activity predecessor ON predecessor.project_id=a.project_id
                AND predecessor.project_default_workflow_revision=a.project_default_workflow_revision-1
            LEFT JOIN workflow_definitions previous ON previous.revision=predecessor.definition_revision
            GROUP BY p.id
            HAVING p.default_workflow_revision<>count(a.sequence)
                OR p.default_workflow_revision IS NOT max(a.project_default_workflow_revision)
                OR count(*) FILTER (WHERE a.sequence IS NOT NULL AND (
                    target.workflow_id IS NULL
                    OR (a.project_default_workflow_revision=1 AND
                        (a.kind<>'project_created'
                         OR (p.id=?1 AND a.actor IS NOT 'server')
                         OR (p.id<>?1 AND a.actor='server')
                         OR (p.id=?1 AND
                            (target.workflow_id IS NOT ?2 OR a.definition_revision IS NOT ?3))))
                    OR (a.project_default_workflow_revision>1 AND
                        (a.kind<>'project_default_workflow_changed' OR predecessor.sequence IS NULL
                         OR predecessor.sequence>=a.sequence OR target.workflow_id=previous.workflow_id))
                    OR (a.project_default_workflow_revision=p.default_workflow_revision
                        AND target.workflow_id IS NOT p.default_workflow_id)))<>0
        )",
        params![
            agent_work::PROJECT,
            definitions::STARTER_WORKFLOW.to_string(),
            WORKFLOW_REVISION
        ],
        |row| row.get(0),
    )?;
    anyhow::ensure!(consistent, "inconsistent project default workflow history");

    // Compare initial and later default assignments with the head at each event.
    let defaults_match: bool = db.query_row(
        "WITH timeline AS (
            SELECT d.workflow_id,a.sequence,a.definition_revision,0 AS default_change
            FROM activity a JOIN workflow_definitions d ON d.revision=a.definition_revision
            WHERE a.kind='workflow_definition_published'
            UNION ALL
            SELECT d.workflow_id,a.sequence,a.definition_revision,1
            FROM activity a JOIN workflow_definitions d ON d.revision=a.definition_revision
            WHERE a.project_default_workflow_revision IS NOT NULL
         ), history AS (
            SELECT workflow_id,definition_revision,default_change,
                   max(sequence) FILTER (WHERE NOT default_change)
                       OVER (PARTITION BY workflow_id ORDER BY sequence) AS head_sequence
            FROM timeline
         )
         SELECT NOT EXISTS (
             SELECT 1 FROM history h
             LEFT JOIN activity published ON published.sequence=h.head_sequence
             WHERE h.default_change AND h.definition_revision IS NOT published.definition_revision
         )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        defaults_match,
        "project default workflow event does not match the historical head"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_workflow_history_keeps_each_projects_own_assignments() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let workflow_id = Uuid::new_v4();
        let state_id = Uuid::new_v4();
        let workflow = store.create_workflow(
            "test-user",
            &serde_json::to_vec(&json!({
                "id": workflow_id, "name": "Sibling initial workflow", "initial_state_id": state_id,
                "states": [{"id": state_id, "name": "Work", "category": "active", "position": 0}],
                "transitions": []
            }))?,
        )?;
        let mut tx = store
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        project_registry::create(
            &mut tx,
            "sibling",
            "Ops / Night Shift ",
            workflow_id,
            workflow.revision,
        )?;
        tx.execute(
            "UPDATE projects SET default_workflow_id=?,default_workflow_revision=2 WHERE id='sibling'",
            [definitions::STARTER_WORKFLOW.to_string()],
        )?;
        tx.execute(
            "INSERT INTO activity(kind,actor,project_id,project_default_workflow_revision,definition_revision)
             VALUES('project_default_workflow_changed','user','sibling',2,?)",
            [WORKFLOW_REVISION],
        )?;
        tx.commit()?;
        let db = &store.db;
        let name: String =
            db.query_row("SELECT name FROM projects WHERE id='sibling'", [], |row| {
                row.get(0)
            })?;
        assert_eq!(name, "Ops / Night Shift ");
        verify_default_workflow_history(db)?;

        let inconsistent = "inconsistent project default workflow history";
        for (change, expected) in [
            (
                "DELETE FROM activity WHERE project_id='sibling' AND kind='project_created'",
                inconsistent,
            ),
            (
                "UPDATE projects SET default_workflow_id=(SELECT d.workflow_id
                     FROM activity a JOIN workflow_definitions d ON d.revision=a.definition_revision
                     WHERE a.project_id='sibling' AND a.kind='project_created')
                 WHERE id='sibling'",
                inconsistent,
            ),
            (
                "UPDATE activity SET project_id='default'
                 WHERE project_id='sibling' AND kind='project_default_workflow_changed'",
                inconsistent,
            ),
            (
                "UPDATE activity SET sequence=0
                 WHERE project_id='sibling' AND kind='project_created'",
                "project default workflow event does not match the historical head",
            ),
        ] {
            let tx = db.unchecked_transaction()?;
            assert_eq!(tx.execute(change, [])?, 1);
            let error = verify_default_workflow_history(&tx).unwrap_err();
            assert_eq!(error.to_string(), expected, "{change}");
            tx.rollback()?;
        }
        verify_default_workflow_history(db)?;
        Ok(())
    }

    #[test]
    fn lifecycle_history_can_reference_a_sibling_without_configuring_pickup() -> anyhow::Result<()>
    {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let workflow_id = Uuid::new_v4();
        let state_id = Uuid::new_v4();
        let workflow = store.create_workflow(
            "test-user",
            &serde_json::to_vec(&json!({
                "id": workflow_id, "name": "Sibling workflow", "initial_state_id": state_id,
                "states": [{"id": state_id, "name": "Work", "category": "active", "position": 0}],
                "transitions": []
            }))?,
        )?;
        let issue = recovery_tests::issue(&mut store);
        let db = &store.db;
        db.execute_batch(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'sibling','sibling',default_workflow_id FROM projects WHERE id='default';
             INSERT INTO activity(kind,actor,project_id,project_default_workflow_revision,definition_revision)
             SELECT kind,'user','sibling',project_default_workflow_revision,definition_revision
             FROM activity WHERE kind='project_created' AND project_id='default';",
        )?;
        db.execute(
            "INSERT INTO activity(kind,actor,project_id,project_default_workflow_revision,definition_revision)
             VALUES('project_default_workflow_changed','user','sibling',2,?)",
            [workflow.revision],
        )?;
        db.execute(
            "UPDATE projects SET default_workflow_id=?,default_workflow_revision=2 WHERE id='sibling'",
            [workflow_id.to_string()],
        )?;
        db.execute(
            "INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline)
             SELECT 'fixture-run',?,id,seed_id,'{}',10 FROM runners",
            [issue.to_string()],
        )?;

        let history = db
            .prepare(
                "SELECT kind,project_default_workflow_revision,definition_revision
                 FROM activity WHERE project_id='sibling' ORDER BY sequence",
            )?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, u32>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            history,
            [
                ("project_created".into(), 1, WORKFLOW_REVISION),
                (
                    "project_default_workflow_changed".into(),
                    2,
                    workflow.revision
                ),
            ]
        );
        for (kind, revision) in [("project_pickup_paused", 2), ("project_pickup_resumed", 3)] {
            let result = db.execute(
                "INSERT INTO activity(kind,actor,project_id,project_pickup_revision)
                 VALUES(?,'user','missing-project',?)",
                params![kind, revision],
            );
            assert!(
                matches!(result, Err(rusqlite::Error::SqliteFailure(error, _))
                if error.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY)
            );
        }
        assert!(
            db.execute("INSERT INTO configured_project(id) VALUES('sibling')", [])
                .is_err()
        );
        assert!(
            db.execute(
                "INSERT INTO activity(kind,actor,project_id,issue_id,issue_version)
             VALUES('issue_created','user','sibling',?,1)",
                [issue.to_string()],
            )
            .is_err()
        );
        assert!(
            db.execute(
                "INSERT INTO activity(kind,actor,project_id,run_id)
             VALUES('agent_registered','runner','sibling','fixture-run')",
                [],
            )
            .is_err()
        );
        Ok(())
    }
}
