//! Private prototype of current project/state pair settings.
use super::*;
use shunt::routing::ModelEffort;

// An explicit setting is authoritative. Absent rows keep the current prototype
// running on the existing fixed pair; public omission policy is undecided.
pub(super) fn allows_sql(project: &str, state: &str) -> String {
    format!(
        "NOT EXISTS (
             SELECT 1 FROM project_state_agent_settings setting
             WHERE setting.project_id={project} AND setting.state_id={state}
             AND NOT EXISTS (
                 SELECT 1 FROM json_each(setting.pairs) pair
                 WHERE pair.value->>'model'=?2 AND pair.value->>'effort'=?3
             )
         )"
    )
}

pub(super) fn allows_fixed(db: &Connection, project: &str, state: &str) -> Result<bool> {
    Ok(db
        .prepare_cached(&format!("SELECT {}", allows_sql("?1", "?4")))?
        .query_row(
            params![project, FIXED_CHOICE.model, FIXED_CHOICE.effort, state],
            |row| row.get(0),
        )?)
}

const MAX_PAIRS: usize = 16;
const MAX_PART_BYTES: usize = 64;

fn valid(pairs: &[ModelEffort<'_>]) -> bool {
    pairs.len() <= MAX_PAIRS
        && pairs.iter().enumerate().all(|(index, pair)| {
            [pair.model, pair.effort]
                .into_iter()
                .all(|part| !part.trim().is_empty() && part.len() <= MAX_PART_BYTES)
                && !pairs[..index].contains(pair)
        })
}

pub(super) fn verify(db: &Connection) -> anyhow::Result<()> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Pair {
        model: String,
        effort: String,
    }

    let mut scan = db.prepare(
        "SELECT pairs, revision>0 AND length(CAST(pairs AS BLOB)) BETWEEN 2 AND 16384
            AND EXISTS(SELECT 1 FROM projects p WHERE p.id=setting.project_id)
            AND EXISTS(SELECT 1 FROM workflow_states s WHERE s.id=setting.state_id)
         FROM project_state_agent_settings setting",
    )?;
    let mut rows = scan.query([])?;
    while let Some(row) = rows.next()? {
        anyhow::ensure!(
            row.get::<_, bool>(1)?,
            "invalid project/state agent setting"
        );
        let stored: String = row.get(0)?;
        let pairs: Vec<Pair> = serde_json::from_str(&stored)
            .map_err(|_| anyhow::anyhow!("invalid project/state agent pairs"))?;
        let pairs: Vec<_> = pairs
            .iter()
            .map(|pair| ModelEffort {
                model: &pair.model,
                effort: &pair.effort,
            })
            .collect();
        anyhow::ensure!(valid(&pairs), "invalid project/state agent pairs");
    }
    Ok(())
}

#[cfg(test)]
fn replace(
    db: &mut Connection,
    project: &str,
    state: &str,
    observed: Option<i64>,
    pairs: &[ModelEffort<'_>],
) -> Result<i64> {
    if !valid(pairs) {
        return Err(Error::Invalid("invalid project/state agent pairs"));
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let existing: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?1)
            AND EXISTS(SELECT 1 FROM current_workflow_states WHERE id=?2 AND kind='active')",
        params![project, state],
        |row| row.get(0),
    )?;
    if !existing {
        return Err(Error::Missing);
    }
    let current: Option<i64> = tx
        .query_row(
            "SELECT revision FROM project_state_agent_settings WHERE project_id=? AND state_id=?",
            params![project, state],
            |row| row.get(0),
        )
        .optional()?;
    if current != observed {
        return Err(Error::Conflict("stale project/state agent setting"));
    }
    let revision = current
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(Error::InvalidActivity)?;
    tx.execute(
        "INSERT INTO project_state_agent_settings VALUES(?,?,?,?)
         ON CONFLICT(project_id,state_id) DO UPDATE SET revision=excluded.revision,pairs=excluded.pairs",
        params![project, state, revision, serde_json::to_string(pairs)?],
    )?;
    tx.commit()?;
    Ok(revision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::agent_work::{Claim, PROJECT, Register};
    use crate::store::recovery_tests::{Fixture, issue};
    use shunt::runner_declaration::Declaration;

    const USER: &str = "test-user";
    const RUNNER: &str = "test-runner";

    #[test]
    fn withdrawal_rechecks_pickup_without_rewriting_committed_outcomes() -> anyhow::Result<()> {
        let state = WorkflowStateId::IMPLEMENT.as_str();
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let first = issue(&mut store);
        let second = issue(&mut store);
        store.install_destination(
            USER,
            ReplacePolicy {
                base_revision: 1,
                source: "package shunt.routing\ndestination := {\"kind\":\"agent\"}".into(),
            },
        )?;
        while let Some(work) = store.next_destination(PROJECT)? {
            store.publish_destination(PROJECT, work.evaluate().unwrap())?;
        }
        let local = [FIXED_CHOICE];
        let generation = store.declare(RUNNER, None, Declaration::local_command())?;
        let mut revision = replace(&mut store.db, PROJECT, state, None, &local)?;
        let register = Register {
            request: Uuid::new_v4(),
            available: store.availability(generation)?.unwrap(),
        };
        revision = replace(&mut store.db, PROJECT, state, Some(revision), &[])?;
        assert!(store.availability(generation)?.is_none());
        assert!(matches!(
            store.register_available(RUNNER, register.clone()),
            Err(Error::CapabilityUnavailable)
        ));
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))?,
            0
        );

        revision = replace(&mut store.db, PROJECT, state, Some(revision), &local)?;
        let assignment = store.register_available(RUNNER, register.clone())?;
        let run = assignment.run_id;
        let key = &assignment.run_key;
        let execution = Uuid::new_v4();
        let agents::Admission::Pending(plan) =
            store.plan_registered_admission(run, key, execution)?
        else {
            anyhow::bail!("expected a pending admission");
        };
        revision = replace(&mut store.db, PROJECT, state, Some(revision), &[])?;
        assert_eq!(
            store.register_available(RUNNER, register.clone())?.run_id,
            run
        );
        assert!(matches!(
            store.plan_registered_admission(run, key, execution),
            Err(Error::CapabilityUnavailable)
        ));
        assert!(matches!(
            store.finish_registered_admission(*plan, key, Ok(None)),
            Err(Error::CapabilityUnavailable)
        ));

        revision = replace(&mut store.db, PROJECT, state, Some(revision), &local)?;
        store.admit_registered(run, key, execution)?;
        let mut queue = store.agent_candidates(key, run, execution)?.into_iter();
        let first_request = serde_json::to_value(Claim {
            execution_id: execution,
            request: Uuid::new_v4(),
            candidate: queue.next().unwrap(),
        })?;
        assert_eq!(first_request["candidate"]["issue"], first.to_string());
        let second_request = Claim {
            execution_id: execution,
            request: Uuid::new_v4(),
            candidate: queue.next().unwrap(),
        };
        assert_eq!(second_request.candidate.issue, second);
        let claim =
            store.take_published_claim(key, run, serde_json::from_value(first_request.clone())?)?;
        replace(&mut store.db, PROJECT, state, Some(revision), &[])?;
        assert!(matches!(
            store.plan_registered_admission(run, key, execution)?,
            agents::Admission::Replay(_)
        ));
        assert_eq!(store.register_available(RUNNER, register)?.run_id, run);
        assert!(store.agent_candidates(key, run, execution)?.is_empty());
        assert_eq!(
            store.take_published_claim(key, run, serde_json::from_value(first_request)?)?,
            claim
        );
        assert!(matches!(
            store.take_published_claim(key, run, second_request),
            Err(Error::CapabilityUnavailable)
        ));

        let result = store.claim_action(
            run,
            key,
            execution,
            claim,
            "complete",
            TakeClaimAction {
                base_version: 1,
                evidence_versions: vec![],
                workflow_revision: WORKFLOW_REVISION,
            },
        )?;
        assert_eq!(
            serde_json::to_value(result)?["state"],
            WorkflowStateId::DONE.as_str()
        );
        assert_eq!(
            store.db.query_row(
                "SELECT count(*) FROM claims WHERE run_id=?",
                [run.to_string()],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        Ok(())
    }

    #[test]
    fn settings_keep_scope_and_revision_after_rename_restart_and_held_restore() -> anyhow::Result<()>
    {
        let state = WorkflowStateId::IMPLEMENT.as_str();
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let workflow = definitions::STARTER_WORKFLOW;
        store.owner_create_project(
            USER,
            crate::project_pause::CreateProject {
                id: "ops".into(),
                name: "Ops".into(),
                workflow_id: workflow,
                workflow_revision: WORKFLOW_REVISION,
            },
        )?;
        let local = [FIXED_CHOICE];
        assert_eq!(replace(&mut store.db, "ops", state, None, &[])?, 1);
        assert!(matches!(
            replace(&mut store.db, "ops", state, None, &local),
            Err(Error::Conflict(_))
        ));
        assert_eq!(replace(&mut store.db, PROJECT, state, None, &local)?, 1);
        assert!(matches!(
            replace(
                &mut store.db,
                "ops",
                state,
                Some(1),
                &[ModelEffort {
                    model: &"é".repeat(33),
                    effort: "fixed"
                }]
            ),
            Err(Error::Invalid(_))
        ));

        let read = |store: &Store, project: &str| -> rusqlite::Result<Option<(i64, String)>> {
            store.db.query_row(
                "SELECT revision,pairs FROM project_state_agent_settings WHERE project_id=? AND state_id=?",
                params![project,state], |row| Ok((row.get(0)?,row.get(1)?))
            ).optional()
        };
        let empty = Some((1, "[]".to_owned()));
        assert_eq!(read(&store, "ops")?, empty);
        let unconfigured: bool = store.db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM project_state_agent_settings WHERE project_id='ops' AND state_id=?)",
            [WorkflowStateId::DONE.as_str()], |row| row.get(0)
        )?;
        assert!(unconfigured);
        let mut graph = store.owner_workflow(USER, workflow, None)?;
        graph
            .states
            .iter_mut()
            .find(|item| item.id.to_string() == state)
            .unwrap()
            .name = "Build renamed".into();
        let published = store.edit_workflow(USER, workflow, &serde_json::to_vec(&graph)?)?;
        assert!(published.revision > WORKFLOW_REVISION);
        issue(&mut store);
        store.create_in_project(
            "ops",
            CreateIssue {
                workflow_revision: None,
                request_id: Uuid::new_v4(),
                task: "Sibling pair fixture".into(),
                blocked_by: Default::default(),
                blocks: Default::default(),
                duplicate_of: None,
            },
        )?;
        store.owner_context_put(
            USER,
            Some("ops"),
            recovery_tests::repository_fixture_item(
                "ops",
                Path::new("/synthetic-repository"),
                Some("main"),
            ),
        )?;
        store.install_destination(
            USER,
            ReplacePolicy {
                base_revision: 1,
                source: "package shunt.routing\ndestination := {\"kind\":\"agent\"}".into(),
            },
        )?;
        for project in [PROJECT, "ops"] {
            while let Some(work) = store.next_destination(project)? {
                store.publish_destination(project, work.evaluate().unwrap())?;
            }
        }
        let scopes = [PROJECT, "ops"]
            .map(|project| format!("{project}/{workflow}/{state}").parse().unwrap());
        let generation = store.declare(
            RUNNER,
            None,
            Declaration::local_command().with_enabled_agents(Some(scopes.into())),
        )?;
        assert_eq!(store.availability(generation)?.unwrap().project_id, PROJECT);
        replace(&mut store.db, "ops", state, Some(1), &local)?;
        replace(&mut store.db, PROJECT, state, Some(1), &[])?;
        assert_eq!(store.availability(generation)?.unwrap().project_id, "ops");
        replace(&mut store.db, "ops", state, Some(2), &[])?;
        assert!(store.availability(generation)?.is_none());
        replace(&mut store.db, PROJECT, state, Some(2), &local)?;
        let empty = Some((3, "[]".to_owned()));
        drop(store);

        let store = fixture.open();
        assert!(!allows_fixed(&store.db, "ops", state)?);
        assert!(allows_fixed(&store.db, PROJECT, state)?);
        drop(store);
        let scratch = tempfile::tempdir()?;
        let bundle = scratch.path().join("backup");
        let restored = scratch.path().join("restored");
        let reference = schema_reference()?;
        crate::backup::backup(&fixture.path(), &bundle, &reference)?;
        crate::backup::verify(&bundle, &reference)?;
        assert!(
            crate::backup::restore(&bundle, &restored, &reference)?
                .restore
                .is_some()
        );
        let store = fixture.open_path(&restored.join("shunt.sqlite"));
        assert!(restore::identity(&store.db)?.is_some());
        assert_eq!(read(&store, "ops")?, empty);
        assert_eq!(
            read(&store, PROJECT)?,
            Some((3, serde_json::to_string(&local)?))
        );
        assert!(!allows_fixed(&store.db, "ops", state)?);

        drop(store);

        // Rehash the mutated disposable bundle so rejection requires validating
        // its settings, rather than finding a stale manifest checksum.
        let image = bundle.join("shunt.sqlite");
        let db = Connection::open(&image)?;
        db.execute(
            "UPDATE project_state_agent_settings SET pairs=? WHERE project_id='ops'",
            [serde_json::to_string(&[FIXED_CHOICE; 2])?],
        )?;
        drop(db);
        let bytes = std::fs::read(&image)?;
        let manifest = bundle.join("manifest.json");
        let mut metadata: Value = serde_json::from_slice(&std::fs::read(&manifest)?)?;
        metadata["bytes"] = json!(bytes.len());
        metadata["sha256"] = json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &bytes
        )));
        std::fs::write(manifest, serde_json::to_vec(&metadata)?)?;
        assert!(
            crate::backup::verify(&bundle, &reference)
                .unwrap_err()
                .to_string()
                .contains("invalid project/state agent pairs")
        );
        let invalid_restore = scratch.path().join("invalid");
        assert!(
            crate::backup::restore(&bundle, &invalid_restore, &reference)
                .unwrap_err()
                .to_string()
                .contains("invalid project/state agent pairs")
        );
        assert!(!invalid_restore.exists());
        Ok(())
    }
}
