//! Internal project records and their initial workflow assignment.
use super::*;

pub(crate) use shunt_api::references::AUTO_PROJECT_ID;

// Even at six JSON bytes per input byte, a name fits in the create body cap
// and a full 32-entry page fits in the CLI response cap with room for metadata.
const NAME_MAX_BYTES: usize = 512;

fn validate_name(name: &[u8]) -> std::result::Result<(), &'static str> {
    if !(1..=NAME_MAX_BYTES).contains(&name.len()) || std::str::from_utf8(name).is_err() {
        return Err("expected a UTF-8 project name of 1 to 512 bytes");
    }
    Ok(())
}

pub(super) fn verify_names(db: &Connection) -> anyhow::Result<()> {
    let mut query = db.prepare("SELECT name FROM projects")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let name = row.get_ref(0)?.as_bytes()?;
        validate_name(name).map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

pub(super) fn create(
    tx: &mut Transaction<'_>,
    id: &str,
    name: &str,
    workflow: Uuid,
    observed_revision: u32,
) -> Result<()> {
    let actor = if id == agent_work::PROJECT {
        "server"
    } else {
        "user"
    };
    create_as(tx, id, name, workflow, observed_revision, actor)
}

fn create_as(
    tx: &mut Transaction<'_>,
    id: &str,
    name: &str,
    workflow: Uuid,
    observed_revision: u32,
    actor: &str,
) -> Result<()> {
    shunt::context::validate_id(id, "invalid project ID").map_err(Error::Invalid)?;
    if id == AUTO_PROJECT_ID {
        return Err(Error::Invalid("project ID auto is reserved"));
    }
    validate_name(name.as_bytes()).map_err(Error::Invalid)?;
    let write = tx.savepoint()?;
    let revision = definitions::workflow_head(&write, workflow)?;
    if revision != observed_revision {
        return Err(Error::Conflict("selected workflow revision changed"));
    }
    let published = write.query_row(
        "SELECT EXISTS(SELECT 1 FROM activity
         WHERE kind='workflow_definition_published' AND definition_revision=?)",
        [revision],
        |row| row.get::<_, bool>(0),
    )?;
    if !published {
        return Err(Error::InvalidActivity);
    }
    let collision = write.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id IN (?1,?2) OR name IN (?1,?2))",
        params![id, name],
        |row| row.get::<_, bool>(0),
    )?;
    if collision {
        return Err(Error::Conflict("project name or ID already in use"));
    }
    write.execute(
        "INSERT INTO projects(id,name,default_workflow_id) VALUES (?,?,?)",
        params![id, name, workflow.to_string()],
    )?;
    write.execute(
        "INSERT INTO activity(kind,actor,project_id,project_default_workflow_revision,definition_revision)
         VALUES('project_created',?,?,1,?)",
        params![actor, id, revision],
    )?;
    write.commit()?;
    Ok(())
}

impl Store {
    pub(crate) fn owner_projects(
        &self,
        key: &str,
        selector: Option<&str>,
        after: Option<&str>,
    ) -> Result<crate::project_pause::ProjectPage> {
        use crate::project_pause::{PROJECT_PAGE_LIMIT, ProjectPage, ProjectRecord};
        use crate::{api_key::Kind, integration_grant::Capability};
        use external_project_grants::GrantScope;
        let tx = self.db.unchecked_transaction()?;
        let selected_grant = if Kind::of(key) == Some(Kind::Integration) {
            let grant = external_project_grants::read_grant(
                &tx,
                &self.keys,
                key,
                Capability::ReadProjects,
            )?;
            if let Some(project) = selector
                && !grant.allows_project(&tx, project)?
            {
                return Err(Error::Unauthorized);
            }
            (grant.scope != GrantScope::All).then_some(grant.grant_id)
        } else {
            execution_access::direct_principal(&tx, &self.keys, key)?;
            None
        };
        if selector.is_some() && after.is_some() {
            return Err(Error::Invalid("choose a project selector or a page cursor"));
        }
        if let Some(selector) = selector {
            crate::issue_reference::explicit_project_id(selector)
                .map_err(|_| Error::Invalid("invalid project selector ID"))?;
        }
        if let Some(cursor) = after {
            shunt::context::validate_id(cursor, "invalid project page cursor")
                .map_err(Error::Invalid)?;
        }
        let selected = selector.is_some();
        let mut stmt = tx.prepare(match (selected_grant.is_some(), selected) {
            (true, false) => {
                "SELECT p.id,p.name,p.default_workflow_id
                FROM external_project_grant_members m JOIN projects p ON p.id=m.project_id
                WHERE m.grant_id=?3 AND m.project_id>?1 ORDER BY m.project_id LIMIT ?2"
            }
            (true, true) => {
                "SELECT p.id,p.name,p.default_workflow_id
                FROM external_project_grant_members m JOIN projects p ON p.id=m.project_id
                WHERE m.grant_id=?3 AND m.project_id=?1 ORDER BY m.project_id LIMIT ?2"
            }
            (false, true) => {
                "SELECT id,name,default_workflow_id FROM projects WHERE id=?1
                AND ?3 IS NULL ORDER BY id LIMIT ?2"
            }
            (false, false) => {
                "SELECT id,name,default_workflow_id FROM projects WHERE id>?1
                AND ?3 IS NULL ORDER BY id LIMIT ?2"
            }
        })?;
        let mut rows = stmt.query(params![
            selector.or(after).unwrap_or(""),
            PROJECT_PAGE_LIMIT + 1,
            selected_grant.map(|id| id.to_string()),
        ])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            items.push(ProjectRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                default_workflow_id: parse_id(&row.get::<_, String>(2)?)?,
            });
        }
        let next_after = if items.len() > PROJECT_PAGE_LIMIT {
            items.pop();
            items.last().map(|item| item.id.clone())
        } else {
            None
        };
        Ok(ProjectPage { items, next_after })
    }

    pub(crate) fn owner_create_project(
        &mut self,
        key: &str,
        body: crate::project_pause::CreateProject,
    ) -> Result<crate::project_pause::ProjectRecord> {
        let actor = execution_access::direct_principal(&self.db, &self.keys, key)?;
        let mut tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        restore::allow_work(&tx)?;
        create_as(
            &mut tx,
            &body.id,
            &body.name,
            body.workflow_id,
            body.workflow_revision,
            actor.id(),
        )?;
        tx.commit()?;
        Ok(crate::project_pause::ProjectRecord {
            id: body.id,
            name: body.name,
            default_workflow_id: body.workflow_id,
        })
    }

    #[cfg(test)]
    pub(crate) fn owner_registry_project<'a>(
        &self,
        key: &str,
        project: &'a str,
    ) -> Result<&'a str> {
        self.owner_issue_project(key, None)?;
        if !self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?)",
            [project],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(Error::Missing);
        }
        Ok(project)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_creation_uses_the_observed_published_head_and_is_atomic() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let owner = "test-user";
        let starter = definitions::STARTER_WORKFLOW;
        let mut edited = store.owner_workflow(owner, starter, None)?;
        let original = edited.revision;
        edited.name = "Revised Starter".into();
        let head = store
            .edit_workflow(owner, starter, &serde_json::to_vec(&edited)?)?
            .revision;
        assert_ne!(head, original);

        // Letter case is significant, even when the alternate spelling is an existing ID.
        let mut tx = store.db.transaction()?;
        create(&mut tx, "case-check", "Default", starter, head)?;
        tx.rollback()?;

        let mut tx = store.db.transaction()?;
        assert_eq!(tx.execute(
            "DELETE FROM activity WHERE kind='workflow_definition_published' AND definition_revision=?",
            [head],
        )?, 1);
        assert!(matches!(
            create(&mut tx, "ops-7", "dispatch", starter, head),
            Err(Error::InvalidActivity)
        ));
        assert_eq!(
            tx.query_row("SELECT count(*) FROM projects", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        tx.rollback()?;

        let mut tx = store.db.transaction()?;
        assert!(matches!(
            create(&mut tx, "ops-7", "dispatch", starter, original),
            Err(Error::Conflict("selected workflow revision changed"))
        ));
        tx.execute_batch(
            "CREATE TEMP TRIGGER reject_fixture_creation BEFORE INSERT ON activity
             WHEN NEW.kind='project_created' AND NEW.project_id='ops-7'
             BEGIN SELECT RAISE(ABORT,'fixture event failure'); END;",
        )?;
        assert!(matches!(
            create(&mut tx, "ops-7", "dispatch", starter, head),
            Err(Error::Database(_))
        ));
        assert_eq!(
            tx.query_row("SELECT count(*) FROM projects", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            tx.query_row(
                "SELECT count(*) FROM activity WHERE kind='project_created'",
                [],
                |row| row.get::<_, i64>(0)
            )?,
            1
        );
        tx.execute_batch("DROP TRIGGER reject_fixture_creation")?;
        create(&mut tx, "ops-7", "dispatch", starter, head)?;
        for (id, name) in [
            ("ops-7", "other name"),
            ("other-id", "dispatch"),
            ("dispatch", "other name"),
            ("other-id", "ops-7"),
        ] {
            assert!(matches!(
                create(&mut tx, id, name, starter, head),
                Err(Error::Conflict("project name or ID already in use"))
            ));
        }
        tx.commit()?;
        let counts = store.db.query_row(
            "SELECT (SELECT count(*) FROM projects),
                    (SELECT count(*) FROM configured_project),
                    (SELECT count(*) FROM activity WHERE kind='project_created')",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )?;
        assert_eq!(counts, (2, 1, 2));

        let mut query = store.db.prepare(
            "SELECT p.id,p.name,a.definition_revision FROM projects p
             JOIN activity a ON a.project_id=p.id AND a.kind='project_created'
             ORDER BY a.sequence",
        )?;
        let records = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u32>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            records,
            [
                ("default".into(), "default".into(), original),
                ("ops-7".into(), "dispatch".into(), head),
            ]
        );
        assert_eq!(store.project_pickup(owner, None)?.name, "default");
        project_pause::verify_default_workflow_history(&store.db)?;
        Ok(())
    }
}
