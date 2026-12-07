//! Audit corrupted deployment bundles without weakening checksum or startup checks.
use super::deployment::{NamedInstance, maintenance, serve_command, success};
use super::restore::stop_server;
use super::*;
use anyhow::Result;

pub(super) struct Snapshot {
    bundle: PathBuf,
    image: PathBuf,
    source: PathBuf,
    original_image: Vec<u8>,
    original_manifest: Value,
}

impl Snapshot {
    pub(super) fn new(root: &Path, instance: &NamedInstance) -> Result<Self> {
        let bundle = root.join("bundle");
        let source = instance.database();
        let image = bundle.join("instances").join(source.file_name().unwrap());
        success(&mut instance.backup(&bundle));
        let original_image = fs::read(&image)?;
        assert_eq!(original_image, fs::read(&source)?);
        let original_manifest = serde_json::from_slice(&fs::read(bundle.join("manifest.json"))?)?;
        Ok(Self {
            bundle,
            image,
            source,
            original_image,
            original_manifest,
        })
    }

    // Update the digest to ensure assertions actually exercise the domain audit.
    fn change(&self, sql: &str) -> Result<()> {
        self.change_with(sql, [])
    }

    fn change_with(&self, sql: &str, parameters: impl rusqlite::Params) -> Result<()> {
        self.change_image(
            |db| {
                assert_eq!(db.execute(sql, parameters)?, 1);
                Ok(())
            },
            false,
        )
    }

    fn change_image(
        &self,
        edit: impl FnOnce(&Connection) -> Result<()>,
        allow_broken_references: bool,
    ) -> Result<()> {
        fs::write(&self.image, &self.original_image)?;
        {
            let db = Connection::open(&self.image)?;
            edit(&db)?;
            let integrity: String = db.pragma_query_value(None, "integrity_check", |r| r.get(0))?;
            assert_eq!(integrity, "ok");
            if !allow_broken_references {
                assert!(
                    db.prepare("PRAGMA foreign_key_check")?
                        .query([])?
                        .next()?
                        .is_none()
                );
            }
        }
        let bytes = fs::read(&self.image)?;
        let mut manifest = self.original_manifest.clone();
        let id = self.image.file_stem().unwrap().to_str().unwrap();
        manifest["instances"][id]["bytes"] = json!(bytes.len());
        manifest["instances"][id]["sha256"] = json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &bytes
        )));
        fs::write(
            self.bundle.join("manifest.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        Ok(())
    }

    fn reject(&self, sql: &str, error: &str, destination: &Path) -> Result<()> {
        self.reject_with(sql, [], error, destination)
    }

    pub(super) fn reject_with(
        &self,
        sql: &str,
        parameters: impl rusqlite::Params,
        error: &str,
        destination: &Path,
    ) -> Result<()> {
        self.change_with(sql, parameters)?;
        self.require_offline_rejection(sql, error, destination)
    }

    pub(super) fn reject_corruption(
        &self,
        case: &str,
        edit: impl FnOnce(&Connection) -> Result<()>,
        allow_broken_references: bool,
        error: &str,
        destination: &Path,
    ) -> Result<()> {
        self.change_image(edit, allow_broken_references)?;
        self.require_offline_rejection(case, error, destination)
    }

    fn require_offline_rejection(&self, case: &str, error: &str, destination: &Path) -> Result<()> {
        let manifest = self.bundle.join("manifest.json");
        let before = fs::read(&self.image)?;
        let manifest_before = fs::read(&manifest)?;
        let verify = maintenance("verify").arg(&self.bundle).output()?;
        let restore = maintenance("restore")
            .arg(&self.bundle)
            .arg(destination)
            .output()?;
        for (verb, result) in [("verify", verify), ("restore", restore)] {
            assert!(
                !result.status.success() && result.stdout.is_empty(),
                "{verb} for {case}: {result:?}"
            );
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(stderr.contains(error), "{verb} for {case}: {stderr}");
        }
        assert!(!destination.exists());
        assert_eq!(fs::read(&self.image)?, before);
        assert_eq!(fs::read(manifest)?, manifest_before);
        assert_eq!(fs::read(&self.source)?, self.original_image);
        Ok(())
    }

    pub(super) fn require_startup_rejection(
        &self,
        root: &Path,
        restored: &Path,
        error: &str,
    ) -> Result<()> {
        fs::copy(&self.image, restored)?;
        let before = fs::read(restored)?;
        let result = serve_command(root, "127.0.0.1:0").output()?;
        assert!(!result.status.success() && result.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(error), "{stderr}");
        assert_eq!(fs::read(restored)?, before);
        Ok(())
    }

    pub(super) fn verify_and_restore(&self, destination: &Path) -> PathBuf {
        let verification = success(maintenance("verify").arg(&self.bundle));
        assert!(verification["instances"]["work"]["schema"].is_number());
        let receipt = success(maintenance("restore").arg(&self.bundle).arg(destination));
        assert!(receipt["instances"]["work"]["restore"]["restore_id"].is_string());
        destination
            .join("instances")
            .join(self.image.file_name().unwrap())
    }
}

#[test]
fn offline_commands_reject_reordered_project_pickup_history() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    for args in [
        ["project", "pause", "--base-revision", "1"],
        ["issue", "create", "--title", "interleaved activity"],
        ["project", "resume", "--base-revision", "2"],
    ] {
        success(
            instance
                .cli()
                .env("SHUNT_PROJECT", "work/default")
                .args(args),
        );
    }
    stop_server(server);
    let snapshot = Snapshot::new(root.path(), &instance)?;
    let clean = snapshot.verify_and_restore(&root.path().join("restored"));
    snapshot.reject(
        "UPDATE activity SET sequence=(SELECT max(sequence)+1 FROM activity)
         WHERE kind='project_pickup_paused' AND project_pickup_revision=2",
        "inconsistent project pickup history",
        &root.path().join("rejected"),
    )?;
    let restored = Connection::open_with_flags(clean, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let interleaved: bool = restored.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM activity e
             JOIN activity p ON p.kind='project_pickup_paused' AND p.project_pickup_revision=2
             JOIN activity r ON r.kind='project_pickup_resumed' AND r.project_pickup_revision=3
             WHERE e.kind='issue_created' AND p.sequence<e.sequence AND e.sequence<r.sequence
         )",
        [],
        |row| row.get(0),
    )?;
    assert!(interleaved);
    Ok(())
}

#[test]
fn startup_and_offline_restore_require_sibling_creation_history() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    stop_server(server);
    let snapshot = Snapshot::new(root.path(), &instance)?;
    let clean_root = root.path().join("restored");
    let clean = snapshot.verify_and_restore(&clean_root);
    snapshot.reject(
        "INSERT INTO projects(id,name,default_workflow_id)
         SELECT 'sibling','sibling',default_workflow_id FROM projects WHERE id='default'",
        "inconsistent project default workflow history",
        &root.path().join("rejected"),
    )?;
    snapshot.require_startup_rejection(
        &clean_root,
        &clean,
        "inconsistent project default workflow history",
    )?;
    Ok(())
}

#[test]
fn project_name_and_relation_bounds_guard_startup_and_offline_restore() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let owner = |args: &[&str]| {
        instance
            .cli()
            .env("SHUNT_PROJECT", "work/default")
            .args(args)
            .output()
    };
    let view = owner(&["project", "show"])?;
    assert!(view.status.success(), "{view:?}");
    let view: Value = serde_json::from_slice(&view.stdout)?;
    let workflow = view["default_workflow_id"].as_str().unwrap();
    let definition = instance
        .instance_cli()
        .args(["workflow", "definition", "show", workflow])
        .output()?;
    assert!(definition.status.success(), "{definition:?}");
    let revision = serde_json::from_slice::<Value>(&definition.stdout)?["revision"].to_string();
    let create = |id: &str, name: &str| {
        owner(&[
            "project",
            "create",
            &format!("work/{id}"),
            "--name",
            name,
            "--workflow-id",
            workflow,
            "--workflow-revision",
            &revision,
        ])
    };
    // Exercise multi-byte UTF-8 and a character that takes six JSON bytes.
    let name = format!(" É{} ", "\u{1}".repeat(508));
    assert_eq!(name.len(), 512);
    let created = create("sibling", &name)?;
    assert!(created.status.success(), "{created:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&created.stdout)?["name"],
        name
    );
    let overlong = format!("{name}x");
    let rejected = create("too-long", &overlong)?;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("HTTP 422"));

    let selected = owner(&["--project", "work/sibling", "issue", "list", "--json"])?;
    assert!(selected.status.success(), "{selected:?}");
    let rejected = owner(&["--project", &name, "issue", "list", "--json"])?;
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("invalid project ID"));
    let list = instance.instance_cli().args(["project", "list"]).output()?;
    assert!(list.status.success(), "{list:?}");
    let catalog: Value = serde_json::from_slice(&list.stdout)?;
    assert_eq!(catalog["items"].as_array().unwrap().len(), 2);
    assert_eq!(catalog["items"][1]["name"], name);
    for project in ["work/default", "work/sibling"] {
        let issue = owner(&[
            "--project",
            project,
            "issue",
            "create",
            "--title",
            "verify archive",
        ])?;
        assert!(issue.status.success(), "{issue:?}");
    }
    let another = owner(&[
        "--project",
        "work/sibling",
        "issue",
        "create",
        "--title",
        "cleared dependency",
    ])?;
    assert!(another.status.success(), "{another:?}");
    let wrong_duplicate = owner(&[
        "issue",
        "duplicate",
        "add",
        "work/default/1",
        "work/sibling/1",
    ])?;
    assert!(!wrong_duplicate.status.success(), "{wrong_duplicate:?}");
    assert!(
        String::from_utf8_lossy(&wrong_duplicate.stderr)
            .contains("duplicate references must use the same project")
    );
    // Keep one current edge and a second pair whose latest event is a remove.
    for (operation, dependent) in [
        ("block", "work/sibling/1"),
        ("unblock", "work/sibling/1"),
        ("block", "work/sibling/1"),
        ("block", "work/sibling/2"),
        ("unblock", "work/sibling/2"),
    ] {
        let result = owner(&["issue", operation, "work/default/1", dependent])?;
        assert!(result.status.success(), "{result:?}");
    }
    let current = owner(&["issue", "show", "work/default/1"])?;
    assert!(current.status.success(), "{current:?}");
    let current: Value = serde_json::from_slice(&current.stdout)?;
    let version = current["version"].to_string();
    for args in [
        &[
            "--project",
            "work/sibling",
            "project",
            "pause",
            "--base-revision",
            "1",
        ][..],
        &[
            "--project",
            "work/sibling",
            "project",
            "archive",
            "--base-revision",
            "1",
        ],
        &[
            "issue",
            "edit",
            "work/default/1",
            "--base-version",
            &version,
            "--task",
            "open project still writes",
        ],
    ] {
        let result = owner(args)?;
        assert!(result.status.success(), "{result:?}");
    }
    stop_server(server);

    let snapshot = Snapshot::new(root.path(), &instance)?;
    let clean_root = root.path().join("restored");
    let clean = snapshot.verify_and_restore(&clean_root);
    for (sql, expected) in [
            (
                "INSERT INTO issue_blockers(dependent,prerequisite)
                 SELECT local.id,sibling.id FROM issues local JOIN issues sibling
                 ON local.project_id='default' AND sibling.project_id='sibling' AND sibling.number=2",
                "invalid cross-project blocker or missing owner activity",
            ),
            (
                "DELETE FROM issue_blockers WHERE dependent=(
                    SELECT id FROM issues WHERE project_id='sibling' AND number=1)",
                "invalid cross-project blocker or missing owner activity",
            ),
            (
                "INSERT INTO issue_blockers(dependent,prerequisite)
                 SELECT sibling.id,local.id FROM issues local JOIN issues sibling
                 ON local.project_id='default' AND sibling.project_id='sibling' AND sibling.number=2",
                "invalid cross-project blocker or missing owner activity",
            ),
            (
                "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
                 SELECT a.sequence,i.id,'blocking_relations_added',i.workflow_state,i.version+1
                 FROM issues i JOIN activity a ON a.kind='issue_edited' WHERE i.project_id='sibling' AND i.number=1",
                "invalid cross-project blocker or missing owner activity",
            ),
            (
                "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
                 SELECT a.sequence,i.id,'blocker_completed',i.workflow_state,i.version+1
                 FROM issues i JOIN activity a ON a.kind='issue_edited' WHERE i.project_id='sibling' AND i.number=1",
                "blocker activity changed an archived issue",
            ),
            (
                "UPDATE issues SET duplicate_of=(SELECT id FROM issues WHERE project_id='sibling' AND number=1)
                 WHERE project_id='default'",
                "issue relation crosses projects",
            ),
            (
                "UPDATE projects SET name=printf('%020000d',0) WHERE id='sibling'",
                "expected a UTF-8 project name of 1 to 512 bytes",
            ),
            (
                "INSERT INTO projects(id,name,default_workflow_id)
                 SELECT 'auto','Reserved project',default_workflow_id FROM projects WHERE id='default'",
                "project ID auto is reserved",
            ),
    ] {
        snapshot.reject(sql, expected, &root.path().join("rejected"))?;
    }
    snapshot.require_startup_rejection(&clean_root, &clean, "project ID auto is reserved")?;
    Ok(())
}

#[test]
fn startup_and_offline_restore_reject_an_altered_singleton_name() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    stop_server(server);

    let snapshot = Snapshot::new(root.path(), &instance)?;
    let clean_root = root.path().join("restored");
    let clean = snapshot.verify_and_restore(&clean_root);
    for (sql, expected) in [
        (
            "UPDATE projects SET name='Default' WHERE id='default'",
            "expected only the configured default project",
        ),
        (
            "UPDATE projects SET name=printf('%05000d',0) WHERE id='default'",
            "expected only the configured default project",
        ),
    ] {
        snapshot.reject(sql, expected, &root.path().join("rejected"))?;
    }
    snapshot.require_startup_rejection(
        &clean_root,
        &clean,
        "expected only the configured default project",
    )?;
    Ok(())
}

#[test]
fn offline_commands_require_creation_to_pin_the_bootstrap_starter_revision() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let http = http();
    let url = &instance.url;
    let owner = &instance.owner;
    let project: Value = http
        .get(format!("{url}/v1/projects/default/pickup"))
        .bearer_auth(owner)
        .send()?
        .error_for_status()?
        .json()?;
    let workflow = project["default_workflow_id"].as_str().unwrap();
    let endpoint = format!("{url}/v1/workflows/{workflow}");
    let mut starter: Value = http
        .get(&endpoint)
        .bearer_auth(owner)
        .send()?
        .error_for_status()?
        .json()?;
    starter["name"] = serde_json::json!("Edited Starter");
    let edited: Value = http
        .put(endpoint)
        .bearer_auth(owner)
        .json(&starter)
        .send()?
        .error_for_status()?
        .json()?;
    assert_ne!(edited["revision"], starter["revision"]);
    assert_eq!(edited["id"], starter["id"]);
    stop_server(server);

    // The later Starter revision really is head at the forged sequence.
    let snapshot = Snapshot::new(root.path(), &instance)?;
    let clean_root = root.path().join("restored");
    let clean = snapshot.verify_and_restore(&clean_root);
    snapshot.reject(
        "UPDATE activity SET sequence=(SELECT max(sequence)+1 FROM activity),
                definition_revision=(SELECT h.revision FROM workflow_heads h
                    JOIN projects p ON p.default_workflow_id=h.id WHERE p.id='default')
             WHERE kind='project_created'",
        "inconsistent project default workflow history",
        &root.path().join("rejected"),
    )?;
    assert!(clean.is_file());
    Ok(())
}

#[test]
fn backup_rejects_comment_edit_history_with_valid_digest_but_invalid_records() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let send = |method, path: &str, body: Value| -> Result<Value> {
        Ok(http()
            .request(method, format!("{url}{path}"))
            .bearer_auth(&instance.owner)
            .json(&body)
            .send()?
            .error_for_status()?
            .json()?)
    };
    use reqwest::Method;
    let issue = send(
        Method::POST,
        "/v1/projects/default/issues",
        json!({"title":"Correction","request_id":Uuid::new_v4()}),
    )?;
    let issue = issue["issue_id"].as_str().unwrap();
    for body in ["Original", "A second comment by the same author"] {
        send(
            Method::POST,
            &format!("/v1/projects/default/issues/{issue}/comments"),
            json!({
                "request_id":Uuid::new_v4(),"blind":true,"body":body,
            }),
        )?;
    }
    send(
        Method::PATCH,
        &format!("/v1/projects/default/issues/{issue}/comments/2"),
        json!({
            "request_id":Uuid::new_v4(),"base_revision":1,"body":"Correction",
        }),
    )?;
    stop_server(server);
    let snapshot = Snapshot::new(root.path(), &instance)?;
    let clean_root = root.path().join("restored");
    let clean = snapshot.verify_and_restore(&clean_root);
    for (sql, expected) in [
        (
            "UPDATE activity SET actor='server' WHERE kind='comment_edited'",
            "inconsistent comment edit activity",
        ),
        (
            "UPDATE issue_comment_edits SET revision=3",
            "inconsistent comment edit activity",
        ),
        (
            "UPDATE issue_comment_edits SET comment_version=3",
            "inconsistent comment edit activity",
        ),
        (
            "DELETE FROM issue_comment_edits",
            "inconsistent comment edit activity",
        ),
        (
            "DELETE FROM issue_comments WHERE issue_version=3",
            "inconsistent comment activity",
        ),
        (
            "UPDATE issue_comments SET body='   ' WHERE issue_version=2",
            "invalid original comment record",
        ),
        (
            "UPDATE issue_comments SET body='before' || char(0) || 'after' WHERE issue_version=2",
            "invalid original comment record",
        ),
        (
            "UPDATE issue_comments SET request_id='not-a-uuid' WHERE issue_version=2",
            "invalid original comment record",
        ),
        (
            "UPDATE issue_comment_edits SET body='   '",
            "invalid comment edit record",
        ),
    ] {
        snapshot.reject(sql, expected, &root.path().join("rejected"))?;
    }
    assert!(clean.is_file());
    Ok(())
}

fn settle_and_report_stop(instance: &NamedInstance, agent: &super::blockers::Agent) {
    let origin = instance.origin.as_str();
    super::transitions::post(
        &format!("{origin}/v1/runs/{}/finish", agent.id()),
        agent.key(),
        json!({"execution_id":agent.execution,
            "report":{"process":{"status":"exited","code":0,"checkouts":[]}}}),
    )
    .error_for_status()
    .unwrap();
    super::transitions::post(
        &format!("{origin}/v1/runs/{}/ownership", agent.id()),
        RUNNER,
        json!({"execution_id":agent.execution,"observation":"stopped"}),
    )
    .error_for_status()
    .unwrap();
}

#[test]
fn offline_commands_require_agent_comments_to_fall_inside_execution_lifetime() -> Result<()> {
    use super::blockers::Agent;
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let issue = instance.issue(&["create", "--title", "Comment target"]);
    let issue = issue["issue_id"].as_str().unwrap();
    let origin = instance.origin.as_str();
    let begin = || Agent::admit(origin, instance.launch_default_agent());
    let comment = |agent: &Agent, request_id: Uuid, body: &str| {
        let response = http()
            .post(format!(
                "{origin}/v1/projects/default/issues/{issue}/comments"
            ))
            .bearer_auth(agent.key())
            .query(&[
                ("run_id", agent.id()),
                ("execution_id", &agent.execution.to_string()),
            ])
            .json(&json!({"request_id":request_id,"blind":true,"body":body}))
            .send()
            .unwrap();
        assert!(response.status().is_success());
    };

    let earlier = begin();
    settle_and_report_stop(&instance, &earlier);
    let author = begin();
    let archived = Uuid::new_v4();
    let live = Uuid::new_v4();
    comment(&author, archived, "Archived comment");
    settle_and_report_stop(&instance, &author);
    let later = begin();
    comment(&later, live, "Live comment");
    stop_server(server);

    let snapshot = Snapshot::new(root.path(), &instance)?;
    let restored = snapshot.verify_and_restore(&root.path().join("restored"));
    let corrupt = root.path().join("rejected");
    const ERROR: &str = "inconsistent comment activity";
    for alternate in [earlier.id(), later.id()] {
        snapshot.reject(
            &format!("UPDATE activity SET actor='{alternate}',run_id='{alternate}'
                 WHERE sequence=(SELECT sequence FROM issue_comments WHERE request_id='{archived}')"),
            ERROR, &corrupt,
        )?;
    }
    snapshot.reject(
        &format!(
            "UPDATE runs SET agent_activity_cutoff=(
           SELECT sequence FROM activity WHERE kind='agent_started' AND run_id=runs.id
         ) WHERE id='{}'",
            author.id()
        ),
        "inconsistent frozen repository activity cutoff",
        &corrupt,
    )?;
    let db = Connection::open_with_flags(restored, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut rows = db.prepare(
        "SELECT c.request_id,c.issue_version,a.run_id FROM issue_comments c
         JOIN activity a USING(sequence) ORDER BY c.sequence",
    )?;
    let observed = rows
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(
        observed,
        [
            (archived.to_string(), 2, author.id().to_owned()),
            (live.to_string(), 3, later.id().to_owned()),
        ]
    );
    Ok(())
}

#[test]
fn offline_commands_reject_inconsistent_record_activity() -> Result<()> {
    use super::blockers::Agent;
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let issue = instance.issue(&["create", "--title", "Comment target"]);
    let issue = issue["issue_id"].as_str().unwrap();
    let other = instance.issue(&["create", "--title", "Other issue"]);
    let other = other["issue_id"].as_str().unwrap();
    let agent = Agent::admit(&instance.origin, instance.launch_default_agent());
    settle_and_report_stop(&instance, &agent);
    instance.issue(&[
        "comment",
        issue,
        "--body",
        "Original owner comment",
        "--blind",
    ]);
    stop_server(server);

    let snapshot = Snapshot::new(root.path(), &instance)?;
    snapshot.verify_and_restore(&root.path().join("restored"));
    let dest = root.path().join("rejected");
    let run = agent.id();
    const SETTLEMENT: &str = "inconsistent run settlement activity";
    const COMMENT: &str = "inconsistent comment activity";
    for (sql, error) in [
        (
            format!(
                "UPDATE activity SET issue_id=NULL WHERE kind='issue_created' AND issue_id='{other}'"
            ),
            "workflow activity provenance",
        ),
        (
            format!("UPDATE runs SET settlement_timestamp=settlement_timestamp+1 WHERE id='{run}'"),
            SETTLEMENT,
        ),
        (
            format!(
                "UPDATE runs SET settlement_sequence=NULL,settlement_timestamp=NULL WHERE id='{run}'"
            ),
            SETTLEMENT,
        ),
        (
            format!(
                "UPDATE runs SET (settlement_sequence,settlement_timestamp)=(
          SELECT sequence,timestamp FROM activity WHERE kind='agent_started' AND run_id='{run}'
        ) WHERE id='{run}'"
            ),
            SETTLEMENT,
        ),
        (
            "UPDATE activity SET kind='issue_edited' WHERE kind='comment_added'".into(),
            COMMENT,
        ),
        (
            format!("UPDATE activity SET issue_id='{other}' WHERE kind='comment_added'"),
            COMMENT,
        ),
        (
            "UPDATE activity SET issue_version=3 WHERE kind='comment_added'".into(),
            COMMENT,
        ),
        (
            format!("UPDATE activity SET actor='{run}',run_id='{run}' WHERE kind='comment_added'"),
            COMMENT,
        ),
    ] {
        snapshot.reject(&sql, error, &dest)?;
    }
    Ok(())
}

#[test]
fn offline_commands_verify_agent_scope_at_the_frozen_graph_revision() -> Result<()> {
    use super::blockers::Agent;
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let pickup: Value = http()
        .get(format!("{}/v1/projects/default/pickup", instance.url))
        .bearer_auth(&instance.owner)
        .send()?
        .error_for_status()?
        .json()?;
    let workflow = pickup["default_workflow_id"].as_str().unwrap();
    let graph_path = format!("{}/v1/workflows/{workflow}", instance.url);
    let mut graph: Value = http()
        .get(&graph_path)
        .bearer_auth(&instance.owner)
        .send()?
        .error_for_status()?
        .json()?;
    let base = graph["revision"].as_i64().unwrap();
    success(instance.cli().args([
        "project",
        "create",
        "work/sibling",
        "--name",
        "Sibling",
        "--workflow-id",
        workflow,
        "--workflow-revision",
        &base.to_string(),
    ]));
    let issue = instance.issue(&["create", "--title", "Frozen agent fixture"]);
    let issue = issue["issue_id"].as_str().unwrap();
    let agent = Agent::admit(&instance.origin, instance.launch_default_agent());
    let claim = agent.claim(&instance.origin, issue);
    let before = instance.history(agent.id());

    let future_state = Uuid::new_v4();
    let alternate_workflow = Uuid::new_v4();
    let alternate_state = Uuid::new_v4();
    graph["name"] = json!("Renamed workflow");
    let states = graph["states"].as_array_mut().unwrap();
    let position = states
        .iter()
        .map(|state| state["position"].as_i64().unwrap())
        .max()
        .unwrap()
        + 1;
    states.push(
        json!({"id":future_state,"name":"New state","position":position,"category":"active"}),
    );
    let edited: Value = http()
        .put(&graph_path)
        .bearer_auth(&instance.owner)
        .json(&graph)
        .send()?
        .error_for_status()?
        .json()?;
    let head = edited["revision"].as_i64().unwrap();
    assert_ne!(head, base);
    let alternate: Value = http().post(format!("{}/v1/workflows", instance.url))
        .bearer_auth(&instance.owner)
        .json(&json!({"id":alternate_workflow,"name":"Other workflow","initial_state_id":alternate_state,
            "states":[{"id":alternate_state,"name":"Other state","position":0,"category":"active"}],
            "transitions":[]}))
        .send()?.error_for_status()?.json()?;
    let alternate_revision = alternate["revision"].as_i64().unwrap();
    stop_server(server);

    let snapshot = Snapshot::new(root.path(), &instance)?;
    let restored_root = root.path().join("restored");
    let restored = snapshot.verify_and_restore(&restored_root);
    let rejected = root.path().join("rejected");
    const SCOPE: &str = "inconsistent frozen agent launch scope";
    for (sql, error) in [
        (format!("UPDATE runs SET agent_state='{future_state}'"), SCOPE),
        (format!("UPDATE runs SET agent_workflow='{alternate_workflow}'"),
            "missing current workflow state for unsettled run"),
        (format!("UPDATE runs SET launch=json_set(launch,'$.workflow_revision',{alternate_revision})"), SCOPE),
        (format!("UPDATE runs SET agent_workflow='{alternate_workflow}', agent_state='{alternate_state}',
                 launch=json_set(launch,'$.workflow_revision',{alternate_revision})"),
            "inconsistent claim activity"),
        ("UPDATE runs SET agent_project='sibling'".into(), "inconsistent claim activity"),
    ] {
        snapshot.reject(&sql, error, &rejected)?;
    }
    // Preserve the clean restored copy for history readback after both failed starts.
    let clean = fs::read(&restored)?;
    snapshot.require_startup_rejection(&restored_root, &restored, "inconsistent claim activity")?;
    snapshot.change(&format!(
        "UPDATE issues SET project_id='sibling' WHERE id='{issue}'"
    ))?;
    snapshot.require_startup_rejection(
        &restored_root,
        &restored,
        "live claim issue lies outside its run project",
    )?;
    fs::write(&restored, clean)?;

    let db = Connection::open_with_flags(&restored, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let (current, frozen, hold, stop): (i64, i64, String, bool) = db.query_row(
        "SELECT h.revision,json_extract(r.launch,'$.workflow_revision'),c.restore_id,r.stop_pending
         FROM runs r JOIN workflow_heads h ON h.id=r.agent_workflow CROSS JOIN restore_control c
         WHERE r.id=?",
        [agent.id()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    assert_eq!((current, frozen), (head, base));
    assert!(Uuid::parse_str(&hold).is_ok());
    assert!(stop);
    let restored_claim: String = db.query_row("SELECT id FROM claims", [], |r| r.get(0))?;
    assert_eq!(restored_claim, claim);
    drop(db);
    let (server, restored_instance) = NamedInstance::open(restored_root, "work", instance.owner);
    let history = restored_instance.history(agent.id());
    for field in [
        "workflow",
        "workflow_revision",
        "state",
        "activity_cutoff",
        "launch_context",
        "admitted_at",
    ] {
        assert_eq!(history[field], before[field], "{field}");
    }
    let status = success(restored_instance.instance_cli().args(["restore", "status"]));
    assert_eq!(status["restore_id"], hold);
    stop_server(server);
    Ok(())
}
