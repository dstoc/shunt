//! Persist settings for the configured project.
use super::*;
use crate::project_pause::{ProjectView, SetDefaultWorkflow, SetPickup};
use rusqlite::TransactionBehavior;

fn read(db: &Connection) -> Result<ProjectView> {
    Ok(db.query_row(
        "SELECT id,default_workflow_id,pickup_paused,pickup_revision,default_workflow_revision
         FROM configured_project JOIN projects USING(id) WHERE id=?",
        [agent_work::PROJECT],
        |row| {
            let project_id: String = row.get(0)?;
            Ok(ProjectView {
                name: project_id.clone(),
                project_id,
                default_workflow_id: row.get(1)?,
                default_workflow_revision: row.get(4)?,
                paused: row.get(2)?,
                revision: row.get(3)?,
            })
        },
    )?)
}

pub(super) fn paused(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT pickup_paused FROM configured_project WHERE id=?",
        [agent_work::PROJECT],
        |row| row.get(0),
    )?)
}

pub(super) fn allow_pickup(db: &Connection) -> Result<()> {
    if paused(db)? {
        return Err(Error::Conflict("project agent pickup is paused"));
    }
    Ok(())
}

impl Store {
    pub(crate) fn project_pickup(&self, key: &str) -> Result<ProjectView> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        read(&self.db)
    }

    pub(crate) fn set_project_default_workflow(
        &mut self,
        key: &str,
        body: SetDefaultWorkflow,
    ) -> Result<(ProjectView, bool)> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        if body.base_revision < 1 {
            return Err(Error::Invalid(
                "expected a positive default workflow revision",
            ));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut control = read(&tx)?;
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
        restore::allow_work(&tx)?;
        let revision = definitions::workflow_head(&tx, body.workflow_id)?;
        let next = next.ok_or(Error::Conflict("default workflow revision exhausted"))?;
        tx.execute(
            "UPDATE projects SET default_workflow_id=?,default_workflow_revision=? WHERE id=?",
            params![workflow, next, control.project_id],
        )?;
        tx.execute(
            "INSERT INTO activity(kind,actor,project_id,project_default_workflow_revision,definition_revision)
             VALUES('project_default_workflow_changed','user',?,?,?)",
            params![control.project_id, next, revision],
        )?;
        tx.commit()?;
        control.default_workflow_id = workflow;
        control.default_workflow_revision = next;
        Ok((control, true))
    }

    pub(crate) fn set_project_pickup(
        &mut self,
        key: &str,
        body: SetPickup,
    ) -> Result<(ProjectView, bool)> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        if body.base_revision < 1 {
            return Err(Error::Invalid("expected a positive pickup revision"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut control = read(&tx)?;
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
        let next = next.ok_or(Error::Conflict("pickup revision exhausted"))?;
        tx.execute(
            "UPDATE configured_project SET pickup_paused=?,pickup_revision=? WHERE id=?",
            params![body.paused, next, control.project_id],
        )?;
        let kind = if body.paused {
            "project_pickup_paused"
        } else {
            "project_pickup_resumed"
        };
        tx.execute(
            "INSERT INTO activity(kind,actor,project_id,project_pickup_revision) VALUES(?,'user',?,?)",
            params![kind, control.project_id, next],
        )?;
        tx.commit()?;
        control.revision = next;
        control.paused = body.paused;
        Ok((control, true))
    }
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let consistent: bool = db.query_row(
        "SELECT p.pickup_revision-1=count(a.sequence)
            AND p.pickup_revision=coalesce(max(a.project_pickup_revision),1)
            AND p.pickup_paused=(p.pickup_revision%2=0)
            AND count(*) FILTER (
                WHERE a.kind IS NOT CASE a.project_pickup_revision%2
                      WHEN 0 THEN 'project_pickup_paused' ELSE 'project_pickup_resumed' END
                AND a.sequence IS NOT NULL)=0
            AND count(*) FILTER (WHERE predecessor.sequence>=a.sequence)=0
         FROM configured_project p LEFT JOIN activity a ON a.project_id=p.id
            AND a.project_pickup_revision IS NOT NULL
         LEFT JOIN activity predecessor ON predecessor.project_id=a.project_id
            AND predecessor.project_pickup_revision=a.project_pickup_revision-1
         WHERE p.id=? GROUP BY p.id",
        [agent_work::PROJECT],
        |row| row.get(0),
    )?;
    anyhow::ensure!(consistent, "inconsistent project pickup history");
    let consistent: bool = db.query_row(
        "SELECT p.default_workflow_revision=count(a.sequence)
            AND p.default_workflow_revision IS max(a.project_default_workflow_revision)
            AND count(*) FILTER (WHERE a.sequence IS NOT NULL AND (
                   (a.project_default_workflow_revision=1 AND
                        (a.kind<>'project_created' OR target.workflow_id<>?2
                         OR a.definition_revision IS NOT ?3))
                OR (a.project_default_workflow_revision>1 AND
                        (a.kind<>'project_default_workflow_changed'
                         OR predecessor.sequence>=a.sequence OR target.workflow_id=previous.workflow_id))
                OR (a.project_default_workflow_revision=p.default_workflow_revision
                    AND target.workflow_id<>p.default_workflow_id)))=0
         FROM projects p LEFT JOIN activity a ON a.project_id=p.id
            AND a.project_default_workflow_revision IS NOT NULL
         LEFT JOIN workflow_definitions target ON target.revision=a.definition_revision
         LEFT JOIN activity predecessor ON predecessor.project_id=a.project_id
            AND predecessor.project_default_workflow_revision=a.project_default_workflow_revision-1
         LEFT JOIN workflow_definitions previous ON previous.revision=predecessor.definition_revision
         WHERE p.id=?1 GROUP BY p.id",
        params![
            agent_work::PROJECT,
            definitions::STARTER_WORKFLOW.to_string(),
            WORKFLOW_REVISION
        ],
        |row| row.get(0),
    )?;
    anyhow::ensure!(consistent, "inconsistent project default workflow history");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_history_can_reference_a_sibling_but_pickup_and_work_events_cannot()
    -> anyhow::Result<()> {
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
            "INSERT INTO projects(id,default_workflow_id)
             SELECT 'sibling',default_workflow_id FROM projects WHERE id='default';
             INSERT INTO activity(kind,actor,project_id,project_default_workflow_revision,definition_revision)
             SELECT kind,actor,'sibling',project_default_workflow_revision,definition_revision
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
             VALUES('fixture-run',?,'runner','synthetic-seed','{}',10)",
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
                 VALUES(?,'user','sibling',?)",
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
