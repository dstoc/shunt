//! Current project/state pair settings.
use super::*;
use shunt::routing::ModelEffort;

pub(super) fn allows_sql(project: &str, state: &str) -> String {
    format!(
        "EXISTS (
             SELECT 1 FROM project_state_agent_settings setting
             WHERE setting.project_id={project} AND setting.state_id={state}
             AND EXISTS (
                 SELECT 1 FROM json_each(setting.pairs) pair
                 WHERE pair.value->>'model'=?2 AND pair.value->>'effort'=?3
             )
         )"
    )
}

pub(super) fn allows_pair(
    db: &Connection,
    project: &str,
    state: &str,
    pair: ModelEffort<'_>,
) -> Result<bool> {
    Ok(db
        .prepare_cached(&format!("SELECT {}", allows_sql("?1", "?4")))?
        .query_row(params![project, pair.model, pair.effort, state], |row| {
            row.get(0)
        })?)
}

#[cfg(test)]
fn allows_fixed(db: &Connection, project: &str, state: &str) -> Result<bool> {
    allows_pair(db, project, state, FIXED_CHOICE)
}

pub(super) fn accepts_any(
    db: &Connection,
    project: &str,
    state: &str,
    available: &[ModelEffort<'_>],
) -> Result<bool> {
    Ok(read(db, project, state)?.pairs.is_some_and(|allowed| {
        allowed
            .iter()
            .any(|pair| available.contains(&pair.borrowed()))
    }))
}

pub(super) enum RouteStateAllowance {
    Unconfigured,
    Disabled,
    NoneAllowed,
    Allowed(Vec<Pair>),
}

pub(super) fn allowed_pairs(db: &Connection, project: &str, state: &str) -> Result<Vec<Pair>> {
    Ok(read(db, project, state)?.pairs.unwrap_or_default())
}

pub(super) fn allowed_route_pairs(
    db: &Connection,
    project: &str,
    state: &str,
    route_pairs: &[shunt_policy::Choice],
) -> Result<RouteStateAllowance> {
    let setting = read(db, project, state)?;
    let Some(allowed) = setting.pairs else {
        return Ok(RouteStateAllowance::Unconfigured);
    };
    if allowed.is_empty() {
        return Ok(RouteStateAllowance::Disabled);
    }
    let filtered: Vec<_> = route_pairs
        .iter()
        .filter(|choice| {
            let candidate = ModelEffort {
                model: &choice.model,
                effort: &choice.effort,
            };
            allowed.iter().any(|pair| pair.borrowed() == candidate)
        })
        .map(|choice| Pair {
            model: choice.model.clone(),
            effort: choice.effort.clone(),
        })
        .collect();
    if filtered.is_empty() {
        Ok(RouteStateAllowance::NoneAllowed)
    } else {
        Ok(RouteStateAllowance::Allowed(filtered))
    }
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

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pair {
    pub(crate) model: String,
    pub(crate) effort: String,
}

impl Pair {
    pub(super) fn borrowed(&self) -> ModelEffort<'_> {
        ModelEffort {
            model: &self.model,
            effort: &self.effort,
        }
    }
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct Setting {
    revision: i64,
    pairs: Option<Vec<Pair>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetPairs {
    pub(crate) base_revision: i64,
    pub(crate) pairs: Vec<Pair>,
}

pub(super) fn seed_starter(tx: &Transaction<'_>) -> Result<()> {
    tx.execute(
        "INSERT INTO project_state_agent_settings VALUES(?,?,1,?)",
        params![
            agent_work::PROJECT,
            WorkflowStateId::IMPLEMENT.as_str(),
            serde_json::to_string(&[FIXED_CHOICE])?
        ],
    )?;
    Ok(())
}

pub(super) fn verify(db: &Connection) -> anyhow::Result<()> {
    let mut scan = db.prepare(
        "SELECT pairs, revision>0 AND length(CAST(pairs AS BLOB)) BETWEEN 2 AND 16384
            AND EXISTS(SELECT 1 FROM projects p WHERE p.id=setting.project_id)
            AND EXISTS(SELECT 1 FROM workflow_states s WHERE s.id=setting.state_id AND s.kind='active')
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
        let pairs: Vec<_> = pairs.iter().map(Pair::borrowed).collect();
        anyhow::ensure!(valid(&pairs), "invalid project/state agent pairs");
    }
    let invalid_event: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM activity a
            WHERE a.kind='project_agent_pairs_changed'
            AND (NOT a.valid_subject OR NOT EXISTS(
                SELECT 1 FROM workflow_states s WHERE s.revision=a.definition_revision
                AND s.id=a.workflow_state AND s.kind='active'
            ))
        )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        !invalid_event,
        "invalid project/state agent setting activity"
    );
    let baseline = serde_json::to_string(&[FIXED_CHOICE])?;
    let valid_provenance: bool = db.query_row(
        "WITH changes AS MATERIALIZED (
             SELECT project_id,workflow_state,count(*) AS updates FROM activity
             WHERE kind='project_agent_pairs_changed'
             GROUP BY project_id,workflow_state
         )
         SELECT EXISTS(
             SELECT 1 FROM project_state_agent_settings WHERE (project_id,state_id)=(?1,?2)
             AND (revision<>1 OR pairs=?3)
         ) AND NOT EXISTS(
             SELECT 1 FROM changes c LEFT JOIN project_state_agent_settings s
             ON (s.project_id,s.state_id)=(c.project_id,c.workflow_state)
             WHERE s.project_id IS NULL
         ) AND NOT EXISTS(
             SELECT 1 FROM project_state_agent_settings s LEFT JOIN changes c
             ON (s.project_id,s.state_id)=(c.project_id,c.workflow_state)
             WHERE s.revision<>coalesce(c.updates,0)+((s.project_id,s.state_id)=(?1,?2))
         )",
        params![
            agent_work::PROJECT,
            WorkflowStateId::IMPLEMENT.as_str(),
            baseline
        ],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        valid_provenance,
        "inconsistent project/state agent setting provenance"
    );
    Ok(())
}

fn active_revision(db: &Connection, state: Uuid) -> Result<u32> {
    db.query_row(
        "SELECT revision FROM current_workflow_states WHERE id=? AND kind='active'",
        [state.to_string()],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::Missing)
}

fn read(db: &Connection, project: &str, state: &str) -> Result<Setting> {
    let row: Option<(i64, String)> = db.query_row(
        "SELECT revision,pairs FROM project_state_agent_settings WHERE project_id=? AND state_id=?",
        params![project, state], |row| Ok((row.get(0)?,row.get(1)?)),
    ).optional()?;
    match row {
        Some((revision, pairs)) => Ok(Setting {
            revision,
            pairs: Some(serde_json::from_str(&pairs)?),
        }),
        None => Ok(Setting {
            revision: 0,
            pairs: None,
        }),
    }
}

#[cfg(test)]
pub(super) fn hold(
    db: &Connection,
    project: &str,
    state: &str,
    declared: &[ModelEffort<'_>],
) -> Result<Option<&'static str>> {
    let setting = read(db, project, state)?;
    Ok(match setting.pairs {
        None => Some("agent_pairs_unconfigured"),
        Some(pairs) if pairs.is_empty() => Some("agent_pickup_disabled"),
        Some(pairs) if !pairs.iter().any(|pair| declared.contains(&pair.borrowed())) => {
            Some("agent_pair_unavailable")
        }
        Some(_) => None,
    })
}

impl Store {
    pub(crate) fn agent_setting(&self, key: &str, project: &str, state: Uuid) -> Result<Setting> {
        self.work_project(key, Some(project))?;
        active_revision(&self.db, state)?;
        read(&self.db, project, &state.to_string())
    }

    pub(crate) fn set_agent_pairs(
        &mut self,
        key: &str,
        project: &str,
        state: Uuid,
        mut body: SetPairs,
    ) -> Result<(Setting, bool)> {
        let (_, principal) = self.work_project(key, Some(project))?;
        if body.pairs.len() > MAX_PAIRS
            || !valid(&body.pairs.iter().map(Pair::borrowed).collect::<Vec<_>>())
        {
            return Err(Error::Invalid("invalid project/state agent pairs"));
        }
        body.pairs
            .sort_unstable_by(|a, b| a.borrowed().cmp(&b.borrowed()));
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        restore::allow_work(&tx)?;
        let definition_revision = active_revision(&tx, state)?;
        let state = state.to_string();
        let current = read(&tx, project, &state)?;
        if current.revision != body.base_revision {
            return Err(Error::Conflict("stale project/state agent setting"));
        }
        if current.pairs.as_ref().is_some_and(|pairs| {
            pairs
                .iter()
                .map(Pair::borrowed)
                .eq(body.pairs.iter().map(Pair::borrowed))
        }) {
            return Ok((current, false));
        }
        project_archive::allow_write(&tx, project)?;
        let revision = current
            .revision
            .checked_add(1)
            .ok_or(Error::InvalidActivity)?;
        tx.execute(
            "INSERT INTO project_state_agent_settings VALUES(?,?,?,?)
             ON CONFLICT(project_id,state_id) DO UPDATE SET revision=excluded.revision,pairs=excluded.pairs",
            params![project, state, revision, serde_json::to_string(&body.pairs)?],
        )?;
        tx.execute(
            "INSERT INTO activity(kind,actor,project_id,workflow_state,definition_revision)
             VALUES('project_agent_pairs_changed',?,?,?,?)",
            params![principal.id(), project, state, definition_revision],
        )?;
        tx.commit()?;
        Ok((
            Setting {
                revision,
                pairs: Some(body.pairs),
            },
            true,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::agent_work::{Claim, PROJECT, Register};
    use crate::store::recovery_tests::{Fixture, issue};
    use shunt::runner_declaration::Declaration;

    const USER: &str = "test-user";
    const RUNNER: &str = "test-runner";

    fn replace(
        store: &mut Store,
        project: &str,
        state: &str,
        observed: Option<i64>,
        pairs: &[ModelEffort<'_>],
    ) -> Result<i64> {
        let (setting, _) = store.set_agent_pairs(
            USER,
            project,
            parse_id(state)?,
            SetPairs {
                base_revision: observed.unwrap_or(0),
                pairs: pairs
                    .iter()
                    .map(|pair| Pair {
                        model: pair.model.into(),
                        effort: pair.effort.into(),
                    })
                    .collect(),
            },
        )?;
        Ok(setting.revision)
    }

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
                source: "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}".into(),
            },
        )?;
        while let Some(work) = store.next_destination(PROJECT)? {
            store.publish_destination(PROJECT, work.evaluate().unwrap())?;
        }
        let local = [FIXED_CHOICE];
        let generation = store.declare(RUNNER, None, Declaration::local_command())?;
        let mut revision = replace(&mut store, PROJECT, state, Some(1), &local)?;
        let register = Register {
            request: Uuid::new_v4(),
            available: store.availability(generation)?.unwrap(),
        };
        revision = replace(&mut store, PROJECT, state, Some(revision), &[])?;
        assert!(store.availability(generation)?.is_none());
        assert!(matches!(
            store.register_available(RUNNER, register.clone()),
            Err(Error::OfferPairWithdrawn)
        ));
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))?,
            0
        );

        revision = replace(&mut store, PROJECT, state, Some(revision), &local)?;
        let assignment = store.register_available(RUNNER, register.clone())?;
        let run = assignment.run_id;
        let key = &assignment.run_key;
        let execution = Uuid::new_v4();
        let agents::Admission::Pending(plan) =
            store.plan_registered_admission(run, key, execution)?
        else {
            anyhow::bail!("expected a pending admission");
        };
        revision = replace(&mut store, PROJECT, state, Some(revision), &[])?;
        assert_eq!(
            store.register_available(RUNNER, register.clone())?.run_id,
            run
        );
        assert!(matches!(
            store.plan_registered_admission(run, key, execution),
            Err(Error::CapabilityUnavailable)
        ));
        assert!(matches!(
            store.finish_registered_admission(*plan, key, Ok(vec![])),
            Err(Error::CapabilityUnavailable)
        ));

        revision = replace(&mut store, PROJECT, state, Some(revision), &local)?;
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
        replace(&mut store, PROJECT, state, Some(revision), &[])?;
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
        assert_eq!(
            hold(&store.db, "ops", state, &[FIXED_CHOICE])?,
            Some("agent_pairs_unconfigured")
        );
        store.db.execute_batch(
            "CREATE TEMP TRIGGER reject_agent_setting_event BEFORE INSERT ON activity
             WHEN NEW.kind='project_agent_pairs_changed' BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )?;
        assert!(matches!(
            replace(&mut store, "ops", state, None, &[]),
            Err(Error::Database(_))
        ));
        assert_eq!(
            hold(&store.db, "ops", state, &[FIXED_CHOICE])?,
            Some("agent_pairs_unconfigured")
        );
        store
            .db
            .execute_batch("DROP TRIGGER reject_agent_setting_event")?;
        assert_eq!(replace(&mut store, "ops", state, None, &[])?, 1);
        assert_eq!(
            hold(&store.db, "ops", state, &[FIXED_CHOICE])?,
            Some("agent_pickup_disabled")
        );
        assert!(matches!(
            replace(&mut store, "ops", state, None, &local),
            Err(Error::Conflict(_))
        ));
        assert_eq!(replace(&mut store, PROJECT, state, Some(1), &local)?, 1);
        assert!(matches!(
            replace(
                &mut store,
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
                workflow_id: None,
                request_id: Uuid::new_v4(),
                title: "Sibling pair fixture".into(),
                description: None,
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
                source: "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"},{\"model\":\"local-command\",\"effort\":\"fixture-other\"}]}".into(),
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
        replace(&mut store, "ops", state, Some(1), &local)?;
        replace(&mut store, PROJECT, state, Some(1), &[])?;
        assert_eq!(store.availability(generation)?.unwrap().project_id, "ops");
        let other = [ModelEffort {
            model: FIXED_CHOICE.model,
            effort: "fixture-other",
        }];
        replace(&mut store, "ops", state, Some(2), &other)?;
        assert_eq!(
            hold(&store.db, "ops", state, &[FIXED_CHOICE])?,
            Some("agent_pair_unavailable")
        );
        assert!(store.availability(generation)?.is_none());
        replace(&mut store, PROJECT, state, Some(2), &local)?;
        let ops_setting = Some((3, serde_json::to_string(&other)?));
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
        assert_eq!(read(&store, "ops")?, ops_setting);
        assert_eq!(
            read(&store, PROJECT)?,
            Some((3, serde_json::to_string(&local)?))
        );
        assert!(!allows_fixed(&store.db, "ops", state)?);

        drop(store);

        // Rehash each deliberately inconsistent copy so the validator checks
        // durable evidence beyond the manifest checksum.
        let image = bundle.join("shunt.sqlite");
        let original = std::fs::read(&image)?;
        let manifest = bundle.join("manifest.json");
        let mut metadata: Value = serde_json::from_slice(&std::fs::read(&manifest)?)?;
        let provenance_error = "inconsistent project/state agent setting provenance";
        for (case, sql, error) in [
            (
                "duplicate-pair",
                "UPDATE project_state_agent_settings SET pairs=json_array(json_extract(pairs,'$[0]'),json_extract(pairs,'$[0]')) WHERE project_id='ops'",
                "invalid project/state agent pairs",
            ),
            (
                "missing-events",
                "DELETE FROM activity WHERE kind='project_agent_pairs_changed' AND project_id='ops'",
                provenance_error,
            ),
            (
                "missing-row",
                "DELETE FROM project_state_agent_settings WHERE project_id='ops'",
                provenance_error,
            ),
            (
                "stale-revision",
                "UPDATE project_state_agent_settings SET revision=revision+1 WHERE project_id='default'",
                provenance_error,
            ),
        ] {
            std::fs::write(&image, &original)?;
            let db = Connection::open(&image)?;
            assert!(db.execute(sql, [])? > 0);
            drop(db);
            let bytes = std::fs::read(&image)?;
            metadata["bytes"] = json!(bytes.len());
            metadata["sha256"] = json!(hex::encode(ring::digest::digest(
                &ring::digest::SHA256,
                &bytes
            )));
            std::fs::write(&manifest, serde_json::to_vec(&metadata)?)?;
            let invalid_restore = scratch.path().join(case);
            for result in [
                crate::backup::verify(&bundle, &reference),
                crate::backup::restore(&bundle, &invalid_restore, &reference),
            ] {
                let actual = result.unwrap_err().to_string();
                assert!(actual.contains(error), "{case}: {actual}");
            }
            assert!(!invalid_restore.exists());
            assert_eq!(std::fs::read(&image)?, bytes);
        }
        Ok(())
    }
}
