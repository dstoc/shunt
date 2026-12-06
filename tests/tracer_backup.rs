//! Exercise the offline commands with a database initialized by the real server.
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde_json::Value;

struct Process(Child);

impl Process {
    fn stop(mut self) -> Result<()> {
        use rustix::process::{Pid, Signal, kill_process};
        kill_process(Pid::from_child(&self.0), Signal::TERM)?;
        let deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            if let Some(status) = self.0.try_wait()? {
                break status;
            }
            ensure!(
                Instant::now() < deadline,
                "server did not exit after SIGTERM"
            );
            thread::sleep(Duration::from_millis(10));
        };
        ensure!(status.success(), "server exited with {status}");
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_shunt"));
    command.env_clear().env("PATH", "/usr/bin:/bin");
    command.env("SHUNT_PROJECT", "default");
    command
}

fn maintenance(action: &str, paths: &[&Path]) -> Result<Value> {
    let output = cli().args(["backup", action]).args(paths).output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

const RUNNER: &str = "sk-shn-6767676767676767676767676767676767676767676767676767676767676767";

fn start_server(database: &Path, _repository: &Path) -> Result<(Process, String)> {
    let fresh = !database.exists();
    let mut server = Process(
        cli()
            .args(["serve", "--listen", "127.0.0.1:0", "--database"])
            .arg(database)
            .env("SHUNT_SERVER_SEED", "ab".repeat(32))
            .env("SHUNT_USER_KEY", "sk-shu-synthetic-test-user")
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let output = server.0.stdout.take().expect("server stdout was piped");
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(output).read_line(&mut line).map(|_| line);
        let _ = ready_tx.send(result);
    });
    let ready = ready_rx.recv_timeout(Duration::from_secs(15))??;
    ensure!(
        ready.starts_with("http://127.0.0.1:"),
        "fixture server did not announce its address"
    );
    let url = ready.trim().to_owned();
    if fresh {
        reqwest::blocking::Client::new()
            .post(format!("{url}/v1/runners"))
            .bearer_auth("sk-shu-synthetic-test-user")
            .json(&serde_json::json!({"name":"fixture runner","bearer":RUNNER}))
            .send()?
            .error_for_status()?;
    }
    Ok((server, url))
}

#[test]
fn incompatible_database_is_left_untouched() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("incompatible.sqlite");
    let bundle = root.path().join("bundle");
    {
        let db = Connection::open(&database)?;
        db.execute_batch(
            "CREATE TABLE fixture(task TEXT);
             INSERT INTO fixture VALUES ('preserve these bytes');",
        )?;
    }
    let before = std::fs::read(&database)?;
    assert!(start_server(&database, root.path()).is_err());
    assert!(maintenance("create", &[&database, &bundle]).is_err());
    assert!(!bundle.exists());
    assert_eq!(std::fs::read(&database)?, before);
    Ok(())
}

#[test]
fn restart_recovers_an_interrupted_sqlite_transaction() -> Result<()> {
    const WRITER_DATABASE: &str = "SHUNT_TEST_HOT_JOURNAL_DATABASE";
    if let Some(database) = std::env::var_os(WRITER_DATABASE) {
        let database = Path::new(&database);
        let db = Connection::open(database)?;
        // A small cache spills changed pages and syncs the rollback journal
        // before the transaction commits.
        db.execute_batch(
            "PRAGMA journal_mode=DELETE;
             PRAGMA synchronous=FULL;
             PRAGMA cache_size=8;
             PRAGMA cache_spill=ON;
             BEGIN EXCLUSIVE;
             UPDATE issues SET task=replace(task,'committed','tentative');",
        )?;
        std::fs::write(database.with_extension("spilled"), [])?;
        std::io::stdin().read_line(&mut String::new())?;
        return Ok(());
    }

    let root = tempfile::tempdir()?;
    let database = root.path().join("shunt.sqlite");
    let (server, _) = start_server(&database, root.path())?;
    server.stop()?;
    Connection::open(&database)?.execute_batch(
        "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<96)
         INSERT INTO issues(number,id,task)
         SELECT n,printf('fixture-%d',n),'committed '||hex(zeroblob(1500)) FROM ids;",
    )?;
    let committed = std::fs::read(&database)?;
    let mut writer = Process(
        Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "restart_recovers_an_interrupted_sqlite_transaction",
            ])
            .env_clear()
            .env(WRITER_DATABASE, &database)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !database.with_extension("spilled").exists() {
        ensure!(writer.0.try_wait()?.is_none(), "fixture writer exited");
        ensure!(Instant::now() < deadline, "fixture writer did not spill");
        thread::sleep(Duration::from_millis(10));
    }
    writer.0.kill()?;
    assert!(!writer.0.wait()?.success());
    let journal = database.with_extension("sqlite-journal");
    let bytes = std::fs::read(&journal)?;
    assert!(bytes.len() > 512 && bytes[..8] != [0; 8]);
    assert!(std::fs::read(&database)? != committed);

    let (server, _) = start_server(&database, root.path())?;
    server.stop()?;
    assert!(!journal.exists());
    let db = Connection::open(&database)?;
    let rows: (i64, i64) = db.query_row(
        "SELECT count(*),sum(task='committed '||hex(zeroblob(1500))) FROM issues",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(rows, (96, 96));
    Ok(())
}

#[test]
fn cli_restores_a_private_copy_without_service_credentials() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("original.sqlite");
    let bundle = root.path().join("bundle");
    let destination = root.path().join("restored");
    let (server, _) = start_server(&database, root.path())?;
    drop(server);
    let source = Connection::open(&database)?;
    source.execute(
        "INSERT INTO issues(number,id,request_id,task,create_task) VALUES(1,'i','q','preserved','preserved')",
        [],
    )?;
    source.execute_batch(
        "INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,
                          execution_id,owner_deadline,stop_pending)
         SELECT 'r',i.id,runner.id,runner.seed_id,
             json_object('workflow_state',i.workflow_state,'workflow_revision',h.revision),
             42,'owner',50,1
         FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN runners runner
         WHERE i.id='i';
         INSERT INTO activity(kind,actor,issue_id,run_id,workflow_state)
         SELECT 'run_assigned',id,'i','r','implement' FROM runners;",
    )?;
    let schema: u32 = source.pragma_query_value(None, "user_version", |r| r.get(0))?;
    drop(source);
    let before = std::fs::read(&database)?;
    let report = maintenance("create", &[&database, &bundle])?;
    assert_eq!(
        report,
        serde_json::json!({"schema":schema,"live_claims":1,"stop_holds":1})
    );
    assert_eq!(report, maintenance("verify", &[&bundle])?);
    let restored_report = maintenance("restore", &[&bundle, &destination])?;
    for (verb, wire) in [("verify", &report), ("restore", &restored_report)] {
        let help = cli().args(["backup", verb, "--help"]).output()?;
        assert!(help.status.success());
        let help = String::from_utf8(help.stdout)?;
        assert!(help.contains("\n  live_claims: number,\n  stop_holds: number,\n"));
        assert!(help.contains("\n  restore?: RestoreInfo,\n"));
        assert_eq!(wire.get("restore").is_some(), verb == "restore");
    }
    assert_eq!(
        restored_report,
        serde_json::from_slice::<Value>(&std::fs::read(
            destination.join("restore-manifest.json")
        )?)?
    );
    assert_eq!(restored_report["live_claims"], report["live_claims"]);
    assert_eq!(restored_report["stop_holds"], report["stop_holds"]);
    let restored = Connection::open(destination.join("shunt.sqlite"))?;
    let restored_schema: u32 =
        restored.pragma_query_value(None, "user_version", |row| row.get(0))?;
    assert_eq!(restored_schema, schema);
    assert_eq!(restored_report["schema"], restored_schema);
    let task: String =
        restored.query_row("SELECT task FROM issues WHERE id='i'", [], |r| r.get(0))?;
    assert_eq!(task, "preserved");
    let history: String =
        restored.query_row("SELECT kind FROM activity WHERE run_id='r'", [], |r| {
            r.get(0)
        })?;
    assert_eq!(history, "run_assigned");
    assert_ne!(
        std::fs::read(destination.join("shunt.sqlite"))?,
        std::fs::read(bundle.join("shunt.sqlite"))?
    );
    assert_eq!(before, std::fs::read(&database)?);
    assert!(maintenance("restore", &[&bundle, &destination]).is_err());
    Ok(())
}

#[test]
fn backup_after_cli_issue_create_and_normal_sigterm() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("live.sqlite");
    let bundle = root.path().join("bundle");
    let destination = root.path().join("restored");
    let (server, url) = start_server(&database, root.path())?;
    let task = "preserve issue through offline backup";
    let output = cli()
        .env("SHUNT_SERVER", &url)
        .args(["issue", "create", "--title", task])
        .env("SHUNT_API_KEY", "sk-shu-synthetic-test-user")
        .output()?;
    ensure!(
        output.status.success(),
        "issue create failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let issue: shunt::protocol::Created = serde_json::from_slice(&output.stdout)?;
    server.stop()?;
    let report = maintenance("create", &[&database, &bundle])?;
    assert_eq!(report["live_claims"], 0);
    assert_eq!(report["stop_holds"], 0);
    assert_eq!(maintenance("verify", &[&bundle])?, report);
    assert!(maintenance("restore", &[&bundle, &destination])?["restore"]["restore_id"].is_string());
    let restored = Connection::open_with_flags(
        destination.join("shunt.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let preserved: String = restored.query_row(
        "SELECT task FROM issues WHERE id=?",
        [issue.issue_id.to_string()],
        |r| r.get(0),
    )?;
    assert_eq!(preserved, task);
    let events: u64 = restored.query_row(
        "SELECT count(*) FROM activity WHERE issue_id=? AND kind='issue_created'",
        [issue.issue_id.to_string()],
        |r| r.get(0),
    )?;
    assert_eq!(events, 1);
    Ok(())
}

#[test]
fn offline_commands_reject_reordered_project_pickup_history() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("live.sqlite");
    let (server, url) = start_server(&database, root.path())?;
    for args in [
        ["project", "pause", "--base-revision", "1"],
        ["issue", "create", "--title", "interleaved activity"],
        ["project", "resume", "--base-revision", "2"],
    ] {
        let output = cli()
            .env("SHUNT_SERVER", &url)
            .args(args)
            .env("SHUNT_API_KEY", "sk-shu-synthetic-test-user")
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    server.stop()?;
    assert_inconsistent_activity_rejected(
        root.path(),
        &database,
        &[(
            "UPDATE activity SET sequence=(SELECT max(sequence)+1 FROM activity)
             WHERE kind='project_pickup_paused' AND project_pickup_revision=2",
            "inconsistent project pickup history",
        )],
    )?;
    let restored = Connection::open_with_flags(
        root.path().join("restored/shunt.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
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
    let database = root.path().join("source.sqlite");
    let (server, _) = start_server(&database, root.path())?;
    server.stop()?;

    assert_inconsistent_activity_rejected(
        root.path(),
        &database,
        &[(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'sibling','sibling',default_workflow_id FROM projects WHERE id='default'",
            "inconsistent project default workflow history",
        )],
    )?;
    let sibling_image = root.path().join("bundle/shunt.sqlite");
    let before = std::fs::read(&sibling_image)?;
    assert!(start_server(&sibling_image, root.path()).is_err());
    assert_eq!(std::fs::read(&sibling_image)?, before);
    Ok(())
}

#[test]
fn project_name_and_relation_bounds_guard_startup_and_offline_restore() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("source.sqlite");
    let (server, url) = start_server(&database, root.path())?;
    let owner = |args: &[&str]| {
        cli()
            .env("SHUNT_API_KEY", "sk-shu-synthetic-test-user")
            .env("SHUNT_SERVER", &url)
            .args(args)
            .output()
    };
    let view = owner(&["project", "show"])?;
    assert!(view.status.success(), "{view:?}");
    let view: Value = serde_json::from_slice(&view.stdout)?;
    let workflow = view["default_workflow_id"].as_str().unwrap();
    let definition = owner(&["workflow", "definition", "show", workflow])?;
    assert!(definition.status.success(), "{definition:?}");
    let revision = serde_json::from_slice::<Value>(&definition.stdout)?["revision"].to_string();
    let create = |id: &str, name: &str| {
        owner(&[
            "project",
            "create",
            id,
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

    let selected = owner(&["--project", "sibling", "issue", "list", "--json"])?;
    assert!(selected.status.success(), "{selected:?}");
    let rejected = owner(&["--project", &name, "issue", "list", "--json"])?;
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("invalid project ID"));
    let list = owner(&["project", "list"])?;
    assert!(list.status.success(), "{list:?}");
    let catalog: Value = serde_json::from_slice(&list.stdout)?;
    assert_eq!(catalog["items"].as_array().unwrap().len(), 2);
    assert_eq!(catalog["items"][1]["name"], name);
    for project in ["default", "sibling"] {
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
        "sibling",
        "issue",
        "create",
        "--title",
        "cleared dependency",
    ])?;
    assert!(another.status.success(), "{another:?}");
    let wrong_duplicate = owner(&["issue", "duplicate", "add", "default/1", "sibling/1"])?;
    assert!(!wrong_duplicate.status.success(), "{wrong_duplicate:?}");
    assert!(
        String::from_utf8_lossy(&wrong_duplicate.stderr)
            .contains("duplicate references must use the same project")
    );
    // Keep one current edge and a second pair whose latest event is a remove.
    for (operation, dependent) in [
        ("block", "sibling/1"),
        ("unblock", "sibling/1"),
        ("block", "sibling/1"),
        ("block", "sibling/2"),
        ("unblock", "sibling/2"),
    ] {
        let result = owner(&["issue", operation, "default/1", dependent])?;
        assert!(result.status.success(), "{result:?}");
    }
    let current = owner(&["issue", "show", "default/1"])?;
    assert!(current.status.success(), "{current:?}");
    let current: Value = serde_json::from_slice(&current.stdout)?;
    let version = current["version"].to_string();
    for args in [
        &[
            "--project",
            "sibling",
            "project",
            "pause",
            "--base-revision",
            "1",
        ][..],
        &[
            "--project",
            "sibling",
            "project",
            "archive",
            "--base-revision",
            "1",
        ],
        &[
            "issue",
            "edit",
            "default/1",
            "--base-version",
            &version,
            "--task",
            "open project still writes",
        ],
    ] {
        let result = owner(args)?;
        assert!(result.status.success(), "{result:?}");
    }
    server.stop()?;

    assert_inconsistent_activity_rejected(
        root.path(),
        &database,
        &[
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
        ],
    )?;
    let image = root.path().join("bundle/shunt.sqlite");
    let before = std::fs::read(&image)?;
    assert!(start_server(&image, root.path()).is_err());
    assert_eq!(std::fs::read(&image)?, before);
    Ok(())
}

#[test]
fn startup_and_offline_restore_reject_an_altered_singleton_name() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("source.sqlite");
    let (server, _) = start_server(&database, root.path())?;
    server.stop()?;

    assert_inconsistent_activity_rejected(
        root.path(),
        &database,
        &[
            (
                "UPDATE projects SET name='Default' WHERE id='default'",
                "expected only the configured default project",
            ),
            (
                "UPDATE projects SET name=printf('%05000d',0) WHERE id='default'",
                "expected only the configured default project",
            ),
        ],
    )?;
    let image = root.path().join("bundle/shunt.sqlite");
    let before = std::fs::read(&image)?;
    assert!(start_server(&image, root.path()).is_err());
    assert_eq!(std::fs::read(&image)?, before);
    Ok(())
}

#[test]
fn offline_commands_require_creation_to_pin_the_bootstrap_starter_revision() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("source.sqlite");
    let (server, url) = start_server(&database, root.path())?;
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()?;
    let owner = "sk-shu-synthetic-test-user";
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
    server.stop()?;

    // The later Starter revision really is head at the forged sequence.
    assert_inconsistent_activity_rejected(
        root.path(),
        &database,
        &[(
            "UPDATE activity SET sequence=(SELECT max(sequence)+1 FROM activity),
                definition_revision=(SELECT h.revision FROM workflow_heads h
                    JOIN projects p ON p.default_workflow_id=h.id WHERE p.id='default')
             WHERE kind='project_created'",
            "inconsistent project default workflow history",
        )],
    )
}

#[test]
fn offline_commands_reject_inconsistent_record_activity() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("source.sqlite");
    let (server, _) = start_server(&database, root.path())?;
    server.stop()?;
    Connection::open(&database)?.execute_batch(
        "INSERT INTO issues(number,id,task,version) VALUES(1,'i','fixture',2),(2,'other','another issue',1);
         INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,execution_id,owner_deadline,recovery)
         VALUES('run','i',(SELECT id FROM runners),(SELECT seed_id FROM runners),'{}',10,'owner',20,'interrupted');
         INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,issue_version)
         VALUES(12,15,'run_started','run','i','run',1),
               (13,20,'run_finished','server','i','run',1),
               (14,30,'comment_added','user','i',NULL,2),
               (15,35,'issue_created','user','other',NULL,1);
         UPDATE runs SET settlement_sequence=13,settlement_timestamp=20 WHERE id='run';
         INSERT INTO issue_comments(issue_id,issue_version,sequence,request_id,base_version,body)
         VALUES('i',2,14,'7870e7fc-fbee-46f5-863b-ec538b49641b',1,'fixture body');",
    )?;
    assert_inconsistent_activity_rejected(
        root.path(),
        &database,
        &[
            (
                "UPDATE activity SET issue_id=NULL WHERE kind='issue_created'",
                "workflow activity provenance",
            ),
            (
                "UPDATE runs SET settlement_timestamp=21",
                "inconsistent run settlement activity",
            ),
            (
                "UPDATE runs SET settlement_sequence=NULL,settlement_timestamp=NULL",
                "inconsistent run settlement activity",
            ),
            (
                "UPDATE runs SET settlement_sequence=12,settlement_timestamp=15",
                "inconsistent run settlement activity",
            ),
            (
                "UPDATE activity SET kind='issue_edited' WHERE sequence=14",
                "inconsistent comment activity",
            ),
            (
                "UPDATE activity SET issue_id='other' WHERE sequence=14",
                "inconsistent comment activity",
            ),
            (
                "UPDATE activity SET issue_version=3 WHERE sequence=14",
                "inconsistent comment activity",
            ),
            (
                "UPDATE activity SET actor='run',run_id='run' WHERE sequence=14",
                "inconsistent comment activity",
            ),
        ],
    )
}

#[test]
fn offline_commands_require_agent_comments_to_fall_inside_execution_lifetime() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("source.sqlite");
    let (server, _) = start_server(&database, root.path())?;
    server.stop()?;
    Connection::open(&database)?.execute_batch(
        "INSERT INTO issues(number,id,task,version) VALUES(1,'i','comment target',3);
         INSERT INTO runs(id,agent_launch_request,agent_project,agent_workflow,agent_state,runner,seed_id,launch,
                          assignment_deadline,execution_id,owner_deadline,agent_activity_cutoff,
                          recovery,settlement_sequence,settlement_timestamp)
         SELECT fixture.id,fixture.id,p.id,d.workflow_id,d.initial,(SELECT id FROM runners),(SELECT seed_id FROM runners),
                json_object('repositories',json_array(),
                            'model','local-command','effort','fixed','guidance','',
                            'harness','local-command','runner_name','fixture runner',
                            'workflow_revision',d.revision,'admitted_at',fixture.started),
                10,fixture.id,50,fixture.started+10,
                CASE WHEN fixture.settled IS NOT NULL THEN 'cancelled' END,fixture.settled+11,fixture.settled
         FROM projects p JOIN workflow_heads h ON h.id=p.default_workflow_id
         JOIN workflow_definitions d ON d.revision=h.revision
         CROSS JOIN (
             SELECT 'earlier' AS id,1 AS started,2 AS settled
             UNION ALL SELECT 'author',3,5
             UNION ALL SELECT 'later',6,NULL
         ) fixture;
         INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,issue_version)
         VALUES(12,1,'agent_started','earlier',NULL,'earlier',NULL),
               (13,2,'agent_cancelled','user',NULL,'earlier',NULL),
               (14,3,'agent_started','author',NULL,'author',NULL),
               (15,4,'comment_added','author','i','author',2),
               (16,5,'agent_cancelled','user',NULL,'author',NULL),
               (17,6,'agent_started','later',NULL,'later',NULL),
               (18,7,'comment_added','later','i','later',3);
         UPDATE runs SET agent_activity_cutoff=(
             SELECT coalesce(max(previous.sequence),0) FROM activity started
             LEFT JOIN activity previous ON previous.sequence<started.sequence
             WHERE started.kind='agent_started' AND started.run_id=runs.id
         ) WHERE id IN ('earlier','author','later');
         INSERT INTO issue_comments(issue_id,issue_version,sequence,request_id,base_version,body)
         VALUES('i',2,15,'7870e7fc-fbee-46f5-863b-ec538b49641b',1,'archived comment'),
               ('i',3,18,'1eb44f2e-92b8-4290-8132-84c8d21eb784',2,'live comment');",
    )?;
    const ERROR: &str = "inconsistent comment activity";
    assert_inconsistent_activity_rejected(
        root.path(),
        &database,
        &[
            (
                "UPDATE activity SET actor='later',run_id='later' WHERE sequence=15",
                ERROR,
            ),
            (
                "UPDATE activity SET actor='earlier',run_id='earlier' WHERE sequence=15",
                ERROR,
            ),
            (
                "UPDATE runs SET agent_activity_cutoff=14 WHERE id='author'",
                "inconsistent frozen repository activity cutoff",
            ),
        ],
    )?;
    let restored = Connection::open(root.path().join("restored/shunt.sqlite"))?;
    let mut rows = restored.prepare(
        "SELECT c.request_id,c.issue_version,c.sequence,a.run_id FROM issue_comments c
         JOIN activity a USING(sequence) ORDER BY sequence",
    )?;
    let observed = rows
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(
        observed,
        [
            (
                "7870e7fc-fbee-46f5-863b-ec538b49641b".into(),
                2,
                15,
                "author".into()
            ),
            (
                "1eb44f2e-92b8-4290-8132-84c8d21eb784".into(),
                3,
                18,
                "later".into()
            ),
        ]
    );
    Ok(())
}

#[test]
fn offline_commands_require_owner_activity_for_pending_attempt_receipts() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("source.sqlite");
    let (server, _) = start_server(&database, root.path())?;
    server.stop()?;
    Connection::open(&database)?.execute_batch(
        r#"INSERT INTO issues(number,id,task,version) VALUES(1,'resumed','resumed fixture',5),(2,'parked','parked fixture',3);
         INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,recovery,
                          settlement_sequence,settlement_timestamp)
         VALUES('resumed-run','resumed',(SELECT id FROM runners),(SELECT seed_id FROM runners),'{"workflow_state":"implement"}',10,'cancelled_before_start',10,20),
               ('parked-run','parked',(SELECT id FROM runners),(SELECT seed_id FROM runners),'{"workflow_state":"implement"}',10,'cancelled_before_start',12,25);
         INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,issue_version,workflow_state)
         VALUES(10,20,'run_cancelled_before_start','user','resumed','resumed-run',3,'implement'),
               (11,19,'issue_resumed','user','resumed','resumed-run',5,'implement'),
               (12,25,'run_cancelled_before_start','user','parked','parked-run',3,'implement');
         INSERT INTO pending_cancellations(run_id,cancel_base_version,resume_base_version)
         VALUES('resumed-run',2,4),('parked-run',2,NULL);"#,
    )?;
    const ERROR: &str = "inconsistent pending cancellation activity";
    assert_inconsistent_activity_rejected(root.path(), &database, &[
        ("DELETE FROM activity WHERE sequence=11", ERROR),
        ("UPDATE activity SET issue_version=6 WHERE sequence=11", ERROR),
        ("UPDATE activity SET issue_id='parked' WHERE sequence=11", ERROR),
        ("UPDATE activity SET workflow_state='done' WHERE sequence=11", ERROR),
        ("UPDATE activity SET sequence=9 WHERE sequence=11", ERROR),
        ("INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,issue_version,workflow_state)
          SELECT 13,timestamp,kind,actor,issue_id,run_id,issue_version,workflow_state FROM activity WHERE sequence=11", ERROR),
        ("UPDATE activity SET actor='external:tracer' WHERE sequence=10", ERROR),
        ("UPDATE pending_cancellations SET cancel_base_version=1 WHERE run_id='parked-run'", ERROR),
        ("UPDATE pending_cancellations SET resume_base_version=3 WHERE run_id='parked-run'", ERROR),
        ("DELETE FROM pending_cancellations WHERE run_id='parked-run'", ERROR),
        ("DELETE FROM pending_cancellations WHERE run_id='resumed-run'", ERROR),
        ("INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,issue_version,workflow_state)
          SELECT 13,timestamp,kind,actor,'parked',run_id,issue_version,workflow_state FROM activity WHERE sequence=11", ERROR),
        ("INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,issue_version,workflow_state)
          SELECT 13,timestamp,kind,actor,issue_id,NULL,issue_version,workflow_state FROM activity WHERE sequence=11", ERROR),
    ])
}

#[test]
fn offline_commands_verify_claim_ownership_and_causal_issue() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("source.sqlite");
    let (server, _) = start_server(&database, root.path())?;
    server.stop()?;
    Connection::open(&database)?.execute_batch(
        r#"INSERT INTO issues(number,id,task) VALUES(1,'claimed','fixture'),(2,'peer','related fixture'),(3,'handed','handed off');
         INSERT INTO issues(number,id,task,workflow_state) VALUES
               (4,'aaaaaaaa-0000-0000-0000-000000000001','former blocker alias','b27b9e16-41d0-486a-90cf-b0681f9a0056'),
               (5,'bbbbbbbb-0000-0000-0000-000000000002','former root now terminal','93bb59f3-2088-4d63-adb0-ffc27db7fc25');
         INSERT INTO issues(number,id,task,workflow_state,state_entry_version) VALUES(6,'child','proposal',NULL,NULL);
         INSERT INTO runs(id,agent_launch_request,agent_project,agent_workflow,agent_state,runner,seed_id,launch,
                          assignment_deadline,execution_id,owner_deadline,agent_activity_cutoff,
                          recovery,settlement_sequence,settlement_timestamp)
         SELECT fixture.id,fixture.request,p.id,d.workflow_id,d.initial,(SELECT id FROM runners),(SELECT seed_id FROM runners),
                json_object('repositories',json_array(),
                            'model','local-command','effort','fixed','guidance','',
                            'harness','local-command','runner_name','fixture runner',
                            'workflow_revision',d.revision,'admitted_at',fixture.admitted_at),
                10,fixture.execution,fixture.owner_deadline,fixture.cutoff,
                fixture.recovery,fixture.sequence,fixture.settled_at
         FROM projects p JOIN workflow_definitions d ON d.workflow_id=p.default_workflow_id
         CROSS JOIN (
             SELECT 'agent' AS id,'first' AS request,10 AS admitted_at,'execution' AS execution,
                    20 AS owner_deadline,2 AS cutoff,'cancelled' AS recovery,21 AS sequence,30 AS settled_at
             UNION ALL SELECT 'other','second',NULL,NULL,NULL,NULL,'launch_timeout',22,40
         ) fixture;
         INSERT INTO claims(id,run_id,issue_id,state_entry,observed_version,request_id,outcome)
         VALUES('c','agent','claimed',1,1,'claim','revoked'),
               ('prior','agent','peer',1,1,'earlier','expired'),
               ('h','agent','handed',1,1,'handoff','handed_off');
         UPDATE runs SET stop_pending=1 WHERE id='agent';
         INSERT INTO claim_handoffs(claim_id,base_version,blockers)
         VALUES('h',1,'[{"issue_id":"aaaaaaaa-0000-0000-0000-000000000001","canonical_issue_id":"bbbbbbbb-0000-0000-0000-000000000002"}]');
         INSERT INTO proposals(child,creator_run,request_id,initial_task,initial_links)
         VALUES('child','agent','proposal request','proposal',json_array(json_array(),json_array('claimed')));
         INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version)
         VALUES(11,10,'agent_started','agent',NULL,'agent',NULL,NULL,NULL),
               (12,11,'issue_claimed','agent','claimed','agent','c','implement',1),
               (13,12,'issue_claimed','agent','peer','agent','prior','implement',1),
               (14,13,'blocking_relations_added','agent','peer','agent','c','implement',1),
               (15,14,'blocking_relations_removed','agent','peer','agent','c','implement',1),
               (16,15,'claim_revoked','user','claimed','agent','c','implement',1),
               (17,16,'issue_claimed','agent','handed','agent','h','implement',1),
               (18,17,'claim_handoff_confirmed','agent','handed','agent','h','implement',2),
               (19,18,'issue_proposed','agent','child','agent',NULL,NULL,1),
               (21,30,'agent_cancelled','user',NULL,'agent',NULL,NULL,NULL),
               (22,40,'run_finished','server',NULL,'other',NULL,NULL,NULL);
         UPDATE runs SET agent_activity_cutoff=(SELECT coalesce(max(sequence),0) FROM activity WHERE sequence<11)
         WHERE id='agent';
         UPDATE issues SET version=2 WHERE id='claimed';
         INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version,run_id)
         SELECT 19,id,'blocking_relations_added',workflow_state,version,NULL FROM issues WHERE id='claimed';"#,
    )?;
    const ERROR: &str = "inconsistent claim activity";
    const BLOCKERS: &str = "invalid claim handoff blockers";
    assert_inconsistent_activity_rejected(
        root.path(),
        &database,
        &[
            ("UPDATE claims SET outcome=NULL WHERE id='prior'", ERROR),
            ("UPDATE activity SET run_id='other' WHERE sequence=14", ERROR),
            ("UPDATE activity SET run_id='other' WHERE sequence=16", ERROR),
            (
                "UPDATE activity SET issue_id='peer' WHERE sequence=16",
                ERROR,
            ),
            ("UPDATE activity SET claim_id=NULL WHERE sequence=12", ERROR),
            ("UPDATE claims SET outcome='expired' WHERE id='c'", ERROR),
            ("DELETE FROM claim_handoffs WHERE claim_id='h'", ERROR),
            ("UPDATE claim_handoffs SET base_version=2 WHERE claim_id='h'", ERROR),
            ("UPDATE claim_handoffs SET blockers='[]' WHERE claim_id='h'", BLOCKERS),
            ("UPDATE claim_handoffs SET blockers='{' WHERE claim_id='h'", BLOCKERS),
            (r#"UPDATE claim_handoffs SET blockers='[{"issue_id":123,"canonical_issue_id":"bbbbbbbb-0000-0000-0000-000000000002"}]' WHERE claim_id='h'"#, BLOCKERS),
            (r#"UPDATE claim_handoffs SET blockers='[{"issue_id":"aaaaaaaa-0000-0000-0000-000000000001","canonical_issue_id":"cccccccc-0000-0000-0000-000000000003"}]' WHERE claim_id='h'"#, BLOCKERS),
            (r#"UPDATE claim_handoffs SET blockers='[{"issue_id":"cccccccc-0000-0000-0000-000000000003","canonical_issue_id":"bbbbbbbb-0000-0000-0000-000000000002"}]' WHERE claim_id='h'"#, BLOCKERS),
            ("UPDATE claim_handoffs SET blockers=replace(blockers,'aaaaaaaa','AAAAAAAA') WHERE claim_id='h'", BLOCKERS),
            ("UPDATE claim_handoffs SET blockers='[' || trim(blockers,'[]') || ',' || trim(blockers,'[]') || ']' WHERE claim_id='h'", BLOCKERS),
            ("UPDATE claim_handoffs SET blockers=blockers || printf('%4096s','') WHERE claim_id='h'", BLOCKERS),
            ("DELETE FROM activity WHERE sequence=18", ERROR),
            ("UPDATE activity SET issue_id='peer' WHERE sequence=18", ERROR),
            ("UPDATE activity SET run_id='other' WHERE sequence=18", ERROR),
            ("INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version)
               SELECT 20,timestamp,kind,actor,issue_id,run_id,claim_id,workflow_state,issue_version
               FROM activity WHERE sequence=18", ERROR),
            ("UPDATE proposals SET initial_links=json_array(json_array(),json_array()) WHERE child='child'", ERROR),
            ("UPDATE proposals SET initial_links=json_array(json_array(),json_array('peer')) WHERE child='child'", ERROR),
            ("UPDATE activity SET issue_version=2 WHERE sequence=19", ERROR),
            ("UPDATE activity_related SET issue_version=1 WHERE sequence=19", ERROR),
            ("UPDATE proposals SET initial_links=json_array(json_array('claimed'),json_array('claimed')) WHERE child='child'", ERROR),
            ("UPDATE activity_related SET issue_id='peer' WHERE sequence=19", ERROR),
            ("UPDATE activity_related SET run_id='other' WHERE sequence=19", ERROR),
            ("DELETE FROM activity_related WHERE sequence=19", ERROR),
            ("DELETE FROM proposals WHERE child='child'", ERROR),
            ("UPDATE activity SET kind='blocking_relations_added',issue_id='claimed' WHERE sequence=19", ERROR),
            ("UPDATE activity SET issue_id='peer' WHERE sequence=19", ERROR),
            ("UPDATE activity SET run_id='other' WHERE sequence=19", ERROR),
            ("UPDATE activity SET claim_id='prior' WHERE sequence=19", ERROR),
            ("UPDATE activity SET workflow_state='implement' WHERE sequence=19", ERROR),
            ("UPDATE proposals SET creator_run='other' WHERE child='child'", ERROR),
        ],
    )?;
    let restored = Connection::open(root.path().join("restored/shunt.sqlite"))?;
    let snapshot: String = restored.query_row(
        "SELECT blockers FROM claim_handoffs WHERE claim_id='h'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        snapshot,
        r#"[{"issue_id":"aaaaaaaa-0000-0000-0000-000000000001","canonical_issue_id":"bbbbbbbb-0000-0000-0000-000000000002"}]"#
    );
    let held: bool =
        restored.query_row("SELECT stop_pending FROM runs WHERE id='agent'", [], |r| {
            r.get(0)
        })?;
    assert!(held);
    Ok(())
}

#[test]
fn offline_commands_verify_agent_scope_at_the_frozen_graph_revision() -> Result<()> {
    use serde_json::json;

    let root = tempfile::tempdir()?;
    let repository = root.path().join("repository");
    std::fs::create_dir(&repository)?;
    for args in [
        vec!["init", "--quiet"],
        vec![
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    ] {
        let status = Command::new("git")
            .current_dir(&repository)
            .args(args)
            .status()?;
        assert!(status.success());
    }
    let database = root.path().join("source.sqlite");
    let (server, url) = start_server(&database, &repository)?;
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;
    let configured: Value = http
        .get(format!("{url}/v1/projects/default/pickup"))
        .bearer_auth("sk-shu-synthetic-test-user")
        .send()?
        .error_for_status()?
        .json()?;
    http.post(format!("{url}/v1/projects"))
        .bearer_auth("sk-shu-synthetic-test-user")
        .json(&json!({"id":"sibling","name":"Sibling",
            "workflow_id":configured["default_workflow_id"],
            "workflow_revision":shunt::workflow::WORKFLOW_REVISION}))
        .send()?
        .error_for_status()?;
    http.post(format!("{url}/v1/issues"))
        .bearer_auth("sk-shu-synthetic-test-user")
        .json(&json!({"request_id":uuid::Uuid::new_v4(),"title":"frozen agent fixture"}))
        .send()?
        .error_for_status()?;
    http.put(format!("{url}/v1/policy")).bearer_auth("sk-shu-synthetic-test-user")
        .json(&json!({"base_revision":1,"source":"package shunt.routing\ndestination := {\"kind\":\"agent\"}"}))
        .send()?.error_for_status()?;
    let mut stream = http
        .post(format!("{url}/v1/work-availability"))
        .bearer_auth(RUNNER)
        .json(&shunt::runner_declaration::Declaration::local_command())
        .send()?
        .error_for_status()?;
    let available: Value = BufReader::new(&mut stream)
        .lines()
        .find_map(|line| match line {
            Ok(line) => line
                .strip_prefix("data:")
                .map(|data| serde_json::from_str(data.trim()).map_err(anyhow::Error::from)),
            Err(error) => Some(Err(error.into())),
        })
        .transpose()?
        .expect("agent availability");
    let registered: shunt::protocol::Assignment = http
        .post(format!("{url}/v1/agent-launches"))
        .bearer_auth(RUNNER)
        .json(&json!({"request":uuid::Uuid::new_v4(),"available":available}))
        .send()?
        .error_for_status()?
        .json()?;
    let execution = uuid::Uuid::new_v4();
    http.post(format!("{url}/v1/runs/{}/start", registered.run_id))
        .bearer_auth(&registered.run_key)
        .json(&json!({"execution_id":execution}))
        .send()?
        .error_for_status()?;
    let agent = format!("{url}/v1/agents/{}", registered.run_id);
    let queue: Vec<Value> = http
        .get(format!("{agent}/queue"))
        .bearer_auth(&registered.run_key)
        .query(&[("execution_id", execution)])
        .send()?
        .error_for_status()?
        .json()?;
    assert_eq!(queue.len(), 1);
    let claim: uuid::Uuid = http
        .post(format!("{agent}/claims"))
        .bearer_auth(&registered.run_key)
        .json(
            &json!({"execution_id":execution,"request":uuid::Uuid::new_v4(),"candidate":queue[0]}),
        )
        .send()?
        .error_for_status()?
        .json()?;
    let history = |url: &str| -> Result<Value> {
        Ok(http
            .get(format!("{url}/v1/agents/{}", registered.run_id))
            .bearer_auth("sk-shu-synthetic-test-user")
            .send()?
            .error_for_status()?
            .json()?)
    };
    let before = history(&url)?;
    drop(stream);
    server.stop()?;

    let future_state = "f59cb73e-330c-4df6-a39d-32debf57b775";
    let alternate_workflow = "c88dde44-8d27-4e9b-96f8-7f4a672c974f";
    let db = Connection::open(&database)?;
    db.execute_batch(
        "BEGIN;
         INSERT INTO workflow_states(revision,id,kind,name,position)
             SELECT 31,id,kind,name || ' renamed',position FROM workflow_states WHERE revision=2;
         INSERT INTO workflow_definitions(revision,initial,workflow_id,name,description)
             SELECT 31,initial,workflow_id,name || ' renamed',description FROM workflow_definitions WHERE revision=2;
         UPDATE workflow_heads SET revision=31 WHERE revision=2;
         INSERT INTO activity(kind,actor,definition_revision) VALUES('workflow_definition_published','user',31);
         INSERT INTO workflow_states VALUES
             (31,'f59cb73e-330c-4df6-a39d-32debf57b775','active','New state',2),
             (32,'93ed62ca-73bf-4225-8cde-00f16c73264c','active','Other state',0);
         INSERT INTO workflow_heads(id,revision) VALUES ('c88dde44-8d27-4e9b-96f8-7f4a672c974f',32);
         INSERT INTO workflow_definitions VALUES
             (32,'93ed62ca-73bf-4225-8cde-00f16c73264c','c88dde44-8d27-4e9b-96f8-7f4a672c974f','Other workflow',NULL);
         INSERT INTO activity(kind,actor,definition_revision) VALUES('workflow_definition_published','server',32);
         COMMIT;",
    )?;
    drop(db);
    let wrong_state = format!("UPDATE runs SET agent_state='{future_state}'");
    let wrong_workflow = format!("UPDATE runs SET agent_workflow='{alternate_workflow}'");
    const ERROR: &str = "inconsistent frozen agent launch scope";
    assert_inconsistent_activity_rejected(
        root.path(),
        &database,
        &[
            (&wrong_state, ERROR),
            (
                &wrong_workflow,
                "missing current workflow state for unsettled run",
            ),
            (
                "UPDATE runs SET launch=json_set(launch,'$.workflow_revision',32)",
                ERROR,
            ),
            (
                "UPDATE runs SET agent_workflow='c88dde44-8d27-4e9b-96f8-7f4a672c974f',
                    agent_state='93ed62ca-73bf-4225-8cde-00f16c73264c',
                    launch=json_set(launch,'$.workflow_revision',32)",
                "inconsistent claim activity",
            ),
            (
                "UPDATE runs SET agent_project='sibling'",
                "inconsistent claim activity",
            ),
        ],
    )?;

    let sibling_run_image = root.path().join("bundle/shunt.sqlite");
    let unchanged = std::fs::read(&sibling_run_image)?;
    assert!(start_server(&sibling_run_image, &repository).is_err());
    assert_eq!(std::fs::read(&sibling_run_image)?, unchanged);

    // Leave the registered run in the configured project and change only the
    // live claim's issue project in a separate offline copy.
    let sibling_claim_image = root.path().join("sibling-claim.sqlite");
    std::fs::copy(&database, &sibling_claim_image)?;
    {
        let db = Connection::open(&sibling_claim_image)?;
        db.pragma_update(None, "foreign_keys", true)?;
        assert_eq!(
            db.execute(
                "UPDATE issues SET project_id='sibling'
                 WHERE id=(SELECT issue_id FROM claims WHERE id=? AND outcome IS NULL)",
                [claim.to_string()],
            )?,
            1
        );
    }
    let unchanged = std::fs::read(&sibling_claim_image)?;
    assert!(start_server(&sibling_claim_image, &repository).is_err());
    assert_eq!(std::fs::read(&sibling_claim_image)?, unchanged);

    let restored = Connection::open(root.path().join("restored/shunt.sqlite"))?;
    let (current, frozen, hold, stop): (i64, i64, String, bool) = restored.query_row(
        "SELECT h.revision,json_extract(r.launch,'$.workflow_revision'),c.restore_id,r.stop_pending
         FROM runs r JOIN workflow_heads h ON h.id=r.agent_workflow CROSS JOIN restore_control c
         WHERE r.id=?",
        [registered.run_id.to_string()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    assert_eq!((current, frozen), (31, 2));
    assert!(uuid::Uuid::parse_str(&hold).is_ok());
    assert!(stop);
    let restored_claim: String =
        restored.query_row("SELECT id FROM claims", [], |row| row.get(0))?;
    assert_eq!(restored_claim, claim.to_string());
    drop(restored);
    let (server, url) = start_server(&root.path().join("restored/shunt.sqlite"), &repository)?;
    let restored_history = history(&url)?;
    for field in [
        "workflow",
        "workflow_revision",
        "state",
        "activity_cutoff",
        "launch_context",
        "admitted_at",
    ] {
        assert_eq!(restored_history[field], before[field], "{field}");
    }
    let status: Value = http
        .get(format!("{url}/v1/restore"))
        .bearer_auth("sk-shu-synthetic-test-user")
        .send()?
        .error_for_status()?
        .json()?;
    assert_eq!(status["restore_id"], hold);
    server.stop()?;

    Ok(())
}

fn assert_inconsistent_activity_rejected(
    root: &Path,
    database: &Path,
    cases: &[(&str, &str)],
) -> Result<()> {
    let source_before = std::fs::read(database)?;
    let bundle = root.join("bundle");
    let report = maintenance("create", &[database, &bundle])?;
    assert_eq!(maintenance("verify", &[&bundle])?, report);
    assert!(
        maintenance("restore", &[&bundle, &root.join("restored")])?["restore"]["restore_id"]
            .is_string()
    );
    let image = bundle.join("shunt.sqlite");
    let original = std::fs::read(&image)?;
    let manifest = bundle.join("manifest.json");
    let mut metadata: Value = serde_json::from_slice(&std::fs::read(&manifest)?)?;
    let destination = root.join("rejected-restore");
    for &(change, expected) in cases {
        std::fs::write(&image, &original)?;
        {
            let db = Connection::open(&image)?;
            assert_eq!(db.execute(change, [])?, 1);
            let integrity: String = db.pragma_query_value(None, "integrity_check", |r| r.get(0))?;
            assert_eq!(integrity, "ok");
            assert!(
                db.prepare("PRAGMA foreign_key_check")?
                    .query([])?
                    .next()?
                    .is_none()
            );
        }
        let changed = std::fs::read(&image)?;
        metadata["bytes"] = serde_json::json!(changed.len());
        metadata["sha256"] = serde_json::json!(hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            &changed
        )));
        let changed_manifest = serde_json::to_vec(&metadata)?;
        std::fs::write(&manifest, &changed_manifest)?;
        let verify_paths = [bundle.as_path()];
        let restore_paths = [bundle.as_path(), destination.as_path()];
        for (action, paths) in [
            ("verify", &verify_paths[..]),
            ("restore", &restore_paths[..]),
        ] {
            let output = cli().args(["backup", action]).args(paths).output()?;
            assert!(
                !output.status.success(),
                "{action} after {change} succeeded"
            );
            assert!(
                output.stdout.is_empty(),
                "{action} after {change} printed a report"
            );
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(error.contains(expected), "{action} after {change}: {error}");
        }
        assert!(!destination.exists());
        assert_eq!(std::fs::read(&image)?, changed);
        assert_eq!(std::fs::read(&manifest)?, changed_manifest);
    }
    assert_eq!(std::fs::read(database)?, source_before);
    Ok(())
}

#[path = "tracer/artifacts.rs"]
mod artifacts;

#[path = "tracer/folders.rs"]
mod folders;

#[test]
fn backup_rejects_comment_edit_history_with_valid_digest_but_invalid_records() -> Result<()> {
    const USER: &str = "sk-shu-synthetic-test-user";
    let root = tempfile::tempdir()?;
    let database = root.path().join("original.sqlite");
    let (server, url) = start_server(&database, root.path())?;
    let send = |method, path: &str, body: Value| -> Result<Value> {
        Ok(reqwest::blocking::Client::new()
            .request(method, format!("{url}{path}"))
            .bearer_auth(USER)
            .json(&body)
            .send()?
            .error_for_status()?
            .json()?)
    };
    use reqwest::Method;
    use serde_json::json;
    use uuid::Uuid;
    let issue = send(
        Method::POST,
        "/v1/issues",
        json!({"title":"Correction","request_id":Uuid::new_v4()}),
    )?;
    let issue = issue["issue_id"].as_str().unwrap();
    for body in ["Original", "A second comment by the same author"] {
        send(
            Method::POST,
            &format!("/v1/issues/{issue}/comments"),
            json!({
                "request_id":Uuid::new_v4(),"blind":true,"body":body,
            }),
        )?;
    }
    send(
        Method::PATCH,
        &format!("/v1/issues/{issue}/comments/2"),
        json!({
            "request_id":Uuid::new_v4(),"base_revision":1,"body":"Correction",
        }),
    )?;
    server.stop()?;
    assert_inconsistent_activity_rejected(
        root.path(),
        &database,
        &[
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
        ],
    )
}
