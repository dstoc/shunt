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
        VALUES('run_assigned','runner','i','r','implement');")?;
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

#[path = "tracer/artifacts.rs"]
mod artifacts;

#[path = "tracer/folders.rs"]
mod folders;
