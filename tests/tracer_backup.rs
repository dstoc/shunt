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

struct Server(Child);

impl Server {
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

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_shunt"));
    command.env_clear().env("PATH", "/usr/bin:/bin");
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

fn start_server(database: &Path, repository: &Path) -> Result<(Server, String)> {
    let mut server = Server(
        cli()
            .args(["serve", "--listen", "127.0.0.1:0", "--database"])
            .arg(database)
            .arg("--repository")
            .arg(repository)
            .args(["--revision", "HEAD"])
            .env("SHUNT_SERVER_SEED", "ab".repeat(32))
            .env("SHUNT_USER_KEY", "synthetic-test-user")
            .env("SHUNT_RUNNER_KEY", "synthetic-test-runner")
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
    Ok((server, ready.trim().to_owned()))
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
fn cli_restores_a_private_copy_without_service_credentials() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("original.sqlite");
    let bundle = root.path().join("bundle");
    let destination = root.path().join("restored");
    let (server, _) = start_server(&database, root.path())?;
    drop(server);
    let source = Connection::open(&database)?;
    source.execute(
        "INSERT INTO issues(id,request_id,task) VALUES('i','q','preserved')",
        [],
    )?;
    source.execute_batch("INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline)
        VALUES('r','i','runner','fingerprint','{}',42);
        INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,execution_id,owner_deadline,recovery,stop_pending)
        VALUES('previous','i','old-runner','fingerprint','{}',1,'old-owner',2,'interrupted',1);
        INSERT INTO activity(kind,actor,issue_id,run_id,workflow_state)
        VALUES('run_assigned','runner','i','r','implement');
        INSERT INTO activity(timestamp,kind,actor,issue_id,run_id,workflow_state)
        VALUES(25,'run_finished','server','i','previous','implement');
        UPDATE runs SET settlement_timestamp=25,settlement_sequence=last_insert_rowid() WHERE id='previous';")?;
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
    assert_eq!(
        restored_report,
        serde_json::from_slice::<Value>(&std::fs::read(
            destination.join("restore-manifest.json")
        )?)?
    );
    assert_eq!(restored_report["live_claims"], report["live_claims"]);
    assert_eq!(restored_report["stop_holds"], report["stop_holds"]);
    let restored = Connection::open(destination.join("shunt.sqlite"))?;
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
        .args(["--server", &url, "issue", "create", "--task", task])
        .env("SHUNT_USER_KEY", "synthetic-test-user")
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
fn offline_commands_reject_inconsistent_record_activity() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("source.sqlite");
    let (server, _) = start_server(&database, root.path())?;
    server.stop()?;
    Connection::open(&database)?.execute_batch(
        "INSERT INTO issues(id,task,version) VALUES('i','fixture',2),('other','another issue',2);
         INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,execution_id,owner_deadline,recovery)
         VALUES('run','i','runner','fingerprint','{}',10,'owner',20,'interrupted');
         INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id,issue_version)
         VALUES(1,15,'run_started','run','i','run',1),
               (2,20,'run_finished','server','i','run',1),
               (3,30,'comment_added','user','i',NULL,2);
         UPDATE runs SET settlement_sequence=2,settlement_timestamp=20 WHERE id='run';
         INSERT INTO issue_comments(issue_id,issue_version,sequence,request_id,base_version,body)
         VALUES('i',2,3,'request',1,'fixture body');",
    )?;
    assert_inconsistent_activity_rejected(
        root.path(),
        &database,
        &[
            (
                "UPDATE runs SET settlement_timestamp=21",
                "inconsistent run settlement activity",
            ),
            (
                "UPDATE runs SET settlement_sequence=NULL,settlement_timestamp=NULL",
                "inconsistent run settlement activity",
            ),
            (
                "UPDATE runs SET settlement_sequence=1,settlement_timestamp=15",
                "inconsistent run settlement activity",
            ),
            (
                "UPDATE activity SET kind='issue_edited' WHERE sequence=3",
                "inconsistent comment activity",
            ),
            (
                "UPDATE activity SET issue_id='other' WHERE sequence=3",
                "inconsistent comment activity",
            ),
            (
                "UPDATE activity SET issue_version=3 WHERE sequence=3",
                "inconsistent comment activity",
            ),
        ],
    )
}

#[test]
fn offline_commands_require_owner_activity_for_pending_attempt_receipts() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("source.sqlite");
    let (server, _) = start_server(&database, root.path())?;
    server.stop()?;
    Connection::open(&database)?.execute_batch(
        r#"INSERT INTO issues(id,task,version) VALUES('resumed','resumed fixture',5),('parked','parked fixture',3);
         INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,recovery,
                          settlement_sequence,settlement_timestamp)
         VALUES('resumed-run','resumed','runner','fingerprint','{"workflow_state":"implement"}',10,'cancelled_before_start',10,20),
               ('parked-run','parked','runner','fingerprint','{"workflow_state":"implement"}',10,'cancelled_before_start',12,25);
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
        std::fs::write(&manifest, serde_json::to_vec(&metadata)?)?;
        let verify_paths = [bundle.as_path()];
        let restore_paths = [bundle.as_path(), destination.as_path()];
        for (action, paths) in [
            ("verify", &verify_paths[..]),
            ("restore", &restore_paths[..]),
        ] {
            let error = maintenance(action, paths).unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "{action} after {change}: {error}"
            );
        }
        assert!(!destination.exists());
        assert_eq!(std::fs::read(&image)?, changed);
    }
    assert_eq!(std::fs::read(database)?, source_before);
    Ok(())
}

#[path = "tracer/artifacts.rs"]
mod artifacts;

#[path = "tracer/folders.rs"]
mod folders;
