use super::deployment::{NamedInstance, maintenance, success};
use super::restore::stop_server;
use super::*;
use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};

fn owner_cli(instance: &NamedInstance) -> Command {
    let mut command = instance.cli();
    command.env("SHUNT_PROJECT", "work/default");
    command
}

fn run(instance: &NamedInstance, args: &[&str]) -> Result<Value> {
    let output = owner_cli(instance).args(args).output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    if output.stdout.is_empty() {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn file_metadata(receipt: &Value) -> Value {
    serde_json::json!({
        "version_id": receipt["version_id"],
        "version": receipt["version"],
        "issue_version": receipt["issue_version"],
        "kind": "file",
        "content_type": null
    })
}

#[test]
fn versions_survive_partial_upload_rollback_replacement_and_restore() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let db = instance.database();
    let url = &instance.url;
    let created = run(
        &instance,
        &["issue", "create", "--title", "publish evidence"],
    )?;
    let issue = created["issue_id"].as_str().unwrap();
    let path = root.path().join("input");
    let file = path.to_str().unwrap();
    let first = vec![0xab; 65536];
    fs::write(&path, &first)?;
    let req = Uuid::new_v4().to_string();
    let upload = [
        "artifact",
        "attach",
        issue,
        "log",
        "--file",
        file,
        "--base-version",
        "1",
        "--request-id",
        &req,
    ];
    let v1 = run(&instance, &upload)?;
    let id1 = v1["version_id"].as_str().unwrap();
    assert_eq!(run(&instance, &upload)?, v1);
    let req2 = Uuid::new_v4().to_string();
    let replace = [
        "artifact",
        "attach",
        issue,
        "log",
        "--file",
        file,
        "--base-version",
        "2",
        "--request-id",
        &req2,
    ];
    let current = ["artifact", "current", issue, "log"];
    // Incomplete HTTP body. Close just the write half and wait for the server's response or EOF.
    let mut socket = TcpStream::connect(instance.origin.trim_start_matches("http://"))?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        socket,
        "POST /instances/work/v1/projects/default/issues/{issue}/artifacts?name=log&request_id={req2}&base_version=2&sha256={} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc",
        "0".repeat(64),
        instance.owner
    )?;
    socket.shutdown(Shutdown::Write)?;
    let mut response = String::new();
    socket.read_to_string(&mut response)?;
    assert!(!response.starts_with("HTTP/1.1 2"));
    assert_eq!(run(&instance, &current)?, file_metadata(&v1));
    let web = Client::builder().timeout(Duration::from_secs(5)).build()?;
    let endpoint = format!("{url}/v1/projects/default/issues/{issue}/artifacts");
    let params = [
        ("name", "log"),
        ("base_version", "2"),
        ("request_id", &req2),
        ("sha256", &"0".repeat(64)),
    ];
    for (body, status) in [(vec![0; 65537], 413), (vec![0; 1], 422)] {
        assert_eq!(
            web.post(&endpoint)
                .bearer_auth(&instance.owner)
                .query(&params)
                .body(body)
                .send()?
                .status()
                .as_u16(),
            status
        );
    }
    let download = format!("{endpoint}/{id1}");
    assert_eq!(
        web.get(&download)
            .bearer_auth("sk-shn-synthetic-test-runner")
            .send()?
            .status()
            .as_u16(),
        403
    );
    let other = run(&instance, &["issue", "create", "--title", "other issue"])?;
    assert_eq!(
        web.get(format!(
            "{url}/v1/projects/default/issues/{}/artifacts/{id1}",
            other["issue_id"].as_str().unwrap()
        ))
        .bearer_auth(&instance.owner)
        .send()?
        .status()
        .as_u16(),
        404
    );
    let served = web.get(download).bearer_auth(&instance.owner).send()?;
    assert_eq!(served.headers()["content-disposition"], "attachment");
    assert_eq!(served.headers()["content-type"], "application/octet-stream");
    stop_server(server);

    Connection::open(&db)?.execute_batch("CREATE TRIGGER fail_event BEFORE INSERT ON activity WHEN NEW.kind='artifact_published' BEGIN SELECT RAISE(ABORT,'fixture'); END")?;
    let (server, instance) = instance.reopen();
    fs::write(&path, b"<html>second version</html>")?;
    assert!(run(&instance, &replace).is_err());
    assert_eq!(run(&instance, &current)?, file_metadata(&v1));
    stop_server(server);
    {
        let sql = Connection::open(&db)?;
        let counts:(i64,i64,i64)=sql.query_row("SELECT (SELECT count(*) FROM artifact_blobs),(SELECT count(*) FROM artifact_versions),(SELECT version FROM issues WHERE id=?)",[issue],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        assert_eq!(counts, (1, 1, 2));
        sql.execute_batch("DROP TRIGGER fail_event")?;
    }
    let (server, instance) = instance.reopen();
    assert!(run(&instance, &upload).is_err());
    let v2 = run(&instance, &replace)?;
    assert_ne!(v2["version_id"], v1["version_id"]);
    assert_eq!(run(&instance, &current)?, file_metadata(&v2));
    fs::write(&path, &first)?;
    assert_eq!(run(&instance, &upload)?, v1);
    run(
        &instance,
        &[
            "artifact",
            "attach",
            issue,
            "copy",
            "--file",
            file,
            "--base-version",
            "3",
        ],
    )?;
    stop_server(server);

    let bundle = root.path().join("bundle");
    let dest = root.path().join("restored");
    let report = success(&mut instance.backup(&bundle));
    assert_eq!(success(maintenance("verify").arg(&bundle)), report);
    let restored_report = success(maintenance("restore").arg(&bundle).arg(&dest));
    assert!(restored_report["instances"]["work"]["restore"]["restore_id"].is_string());
    let restored = dest.join("instances").join(db.file_name().unwrap());
    {
        let sql = Connection::open(&restored)?;
        let counts:(i64,i64,i64)=sql.query_row("SELECT (SELECT count(*) FROM artifact_blobs),(SELECT count(*) FROM artifact_versions),(SELECT count(*) FROM activity WHERE kind='artifact_published')",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        assert_eq!(counts, (2, 3, 3));
    }
    let (_server, instance) = NamedInstance::open(dest, "work", instance.owner);
    assert_eq!(run(&instance, &current)?, file_metadata(&v2));
    let shown = run(&instance, &["artifact", "show", issue, "log", "--json"])?;
    assert_eq!(shown["current"], file_metadata(&v2));
    assert_eq!(shown["history"], serde_json::json!([file_metadata(&v1)]));
    for (version, expected) in [
        ("1", first.as_slice()),
        ("2", b"<html>second version</html>".as_slice()),
    ] {
        let dest = root.path().join(version);
        run(
            &instance,
            &[
                "artifact",
                "get",
                issue,
                "log",
                "--version",
                version,
                "--out",
                dest.to_str().context("test path")?,
            ],
        )?;
        assert_eq!(fs::read(&dest)?, expected);
        assert!(
            run(
                &instance,
                &[
                    "artifact",
                    "get",
                    issue,
                    "log",
                    "--version",
                    version,
                    "--out",
                    dest.to_str().context("test path")?
                ],
            )
            .is_err()
        );
        assert_eq!(fs::read(&dest)?, expected);
    }

    let number = run(&instance, &["issue", "show", issue])?["number"].to_string();
    let latest_path = root.path().join("current-by-name");
    let latest = [
        "artifact",
        "get",
        &number,
        "log",
        "--out",
        latest_path.to_str().unwrap(),
    ];
    run(&instance, &latest)?;
    assert_eq!(fs::read(&latest_path)?, b"<html>second version</html>");

    let historical_path = root.path().join("historical-by-name");
    let historical = [
        "artifact",
        "get",
        issue,
        "log",
        "--version",
        "1",
        "--out",
        historical_path.to_str().unwrap(),
    ];
    run(&instance, &historical)?;
    assert_eq!(fs::read(&historical_path)?, first);

    let rejected_path = root.path().join("rejected");
    for (scope, name) in [
        (issue, "copy"),
        (other["issue_id"].as_str().unwrap(), "log"),
    ] {
        let output = owner_cli(&instance)
            .args(["artifact", "get", scope, name, "--version", "2", "--out"])
            .arg(&rejected_path)
            .output()?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 404"));
        assert!(!rejected_path.exists());
    }

    let denied = owner_cli(&instance)
        .env("SHUNT_API_KEY", "sk-shn-synthetic-test-runner")
        .args(["artifact", "get", issue, "log", "--version", "1", "--out"])
        .arg(&rejected_path)
        .output()?;
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("HTTP 403"));
    assert!(!rejected_path.exists());

    fs::write(&latest_path, b"local report")?;
    assert!(run(&instance, &latest).is_err());
    assert_eq!(fs::read(&latest_path)?, b"local report");
    assert_eq!(run(&instance, &["issue", "show", issue])?["version"], 4);
    Ok(())
}

#[test]
fn admitted_run_reads_artifacts_before_claim_only_in_its_project() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let issue = instance.issue(&["create", "--title", "Evidence"]);
    let id = issue["issue_id"].as_str().unwrap();
    let peer = instance.issue(&["create", "--title", "Peer"]);
    let peer = peer["issue_id"].as_str().unwrap();
    let configured: Value = http()
        .get(format!("{}/v1/projects/default/pickup", instance.url))
        .bearer_auth(&instance.owner)
        .send()?
        .error_for_status()?
        .json()?;
    super::quarantine::post(
        &format!("{}/v1/projects", instance.url),
        &instance.owner,
        serde_json::json!({"id":"ops","name":"Ops","workflow_id":configured["default_workflow_id"],
                           "workflow_revision":shunt::workflow::WORKFLOW_REVISION}),
    )
    .error_for_status()?;
    let sibling = success(
        instance
            .cli()
            .env("SHUNT_PROJECT", "work/ops")
            .args(["issue", "create", "--title", "Sibling"]),
    );
    let sibling = sibling["issue_id"].as_str().unwrap();

    let source = root.path().join("source");
    fs::create_dir(&source)?;
    let file = source.join("report");
    let bytes = vec![0xab; 65536];
    fs::write(&file, &bytes)?;
    let attach = |reference: &str, flag: &str, path: &Path, base: &str| {
        run(
            &instance,
            &[
                "artifact",
                "attach",
                reference,
                "proof",
                flag,
                path.to_str().unwrap(),
                "--base-version",
                base,
            ],
        )
    };
    let old = attach("1", "--file", &file, "1")?;
    let current = attach("1", "--folder", &source, "2")?;
    let other = attach("work/ops/1", "--file", &file, "1")?;
    instance.configure_fixed_runner();
    let origin = &instance.origin;
    let agent = super::blockers::Agent::admit(origin, instance.launch_default_agent());
    let cli = || {
        let mut cmd = command();
        cmd.env("SHUNT_SERVER", origin)
            .env("SHUNT_PROJECT", "work/ops")
            .env("SHUNT_API_KEY", agent.key())
            .env("SHUNT_AGENT_RUN", agent.id())
            .env("SHUNT_AGENT_EXECUTION", agent.execution.to_string());
        cmd
    };
    let list = success(cli().args(["artifact", "list", id]));
    assert_eq!(
        success(cli().args(["--project", "work/default", "artifact", "list", id])),
        list
    );
    assert!(
        !cli()
            .args(["--project", "work/ops", "artifact", "list", id])
            .output()?
            .status
            .success()
    );
    assert_eq!(list["items"][0]["version_id"], current["version_id"]);
    let history = success(cli().args([
        "artifact",
        "show",
        "work/default/1",
        "proof",
        "--before",
        "2",
    ]));
    assert_eq!(history["current"]["manifest"][0]["path"], "report");
    assert_eq!(history["history"][0]["version_id"], old["version_id"]);
    assert_eq!(
        success(cli().args(["artifact", "current", "1", "proof"]))["version_id"],
        current["version_id"]
    );
    let out = root.path().join("folder");
    assert!(
        cli()
            .args(["artifact", "get", "default/1", "proof", "--out"])
            .arg(&out)
            .status()?
            .success()
    );
    assert_eq!(fs::read(out.join("report"))?, bytes);
    let saved = root.path().join("old");
    assert!(
        cli()
            .args(["artifact", "get", id, "proof", "--version", "1", "--out"])
            .arg(&saved)
            .status()?
            .success()
    );
    assert_eq!(fs::read(saved)?, bytes);

    let read = |issue: &str, path: &str, execution: Uuid| {
        http()
            .get(format!("{origin}/v1/issues/{issue}/{path}"))
            .bearer_auth(agent.key())
            .query(&[
                ("run_id", agent.id()),
                ("execution_id", &execution.to_string()),
            ])
            .send()
    };
    let blob = format!("artifacts/{}", old["version_id"].as_str().unwrap());
    let folder = format!("folders/{}", current["version_id"].as_str().unwrap());
    for suffix in [&blob, &folder, &format!("{folder}/member?path=report")] {
        assert_eq!(read(peer, suffix, agent.execution)?.status(), 404);
    }
    assert_eq!(
        read(
            id,
            &format!("artifacts/{}", other["version_id"].as_str().unwrap()),
            agent.execution
        )?
        .status(),
        404
    );
    for reference in [
        sibling,
        "ops/1",
        "other/default/1",
        &Uuid::new_v4().to_string(),
    ] {
        let denied = cli().args(["artifact", "list", reference]).output()?;
        assert!(!denied.status.success() && denied.stdout.is_empty());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("HTTP 404"));
    }
    assert!(
        !cli()
            .args(["artifact", "list", id])
            .env_remove("SHUNT_AGENT_EXECUTION")
            .output()?
            .status
            .success()
    );
    assert_eq!(read(id, &blob, Uuid::new_v4())?.status(), 403);
    assert_eq!(
        http()
            .get(format!("{origin}/v1/issues/{id}/{blob}"))
            .bearer_auth(agent.key())
            .query(&[("run_id", agent.id())])
            .send()?
            .status(),
        422
    );
    assert_eq!(
        http()
            .get(format!("{origin}/v1/issues/{id}/{blob}"))
            .bearer_auth(agent.key())
            .send()?
            .status(),
        403
    );
    assert!(
        !cli()
            .args([
                "artifact",
                "attach",
                id,
                "proof",
                "--base-version",
                "3",
                "--file"
            ])
            .arg(&file)
            .output()?
            .status
            .success()
    );
    super::quarantine::post(
        &format!("{}/v1/agents/{}/cancel", instance.url, agent.id()),
        &instance.owner,
        Value::Null,
    )
    .error_for_status()?;
    assert_eq!(read(id, &blob, agent.execution)?.status(), 403);
    let denied = root.path().join("denied");
    assert!(
        !cli()
            .args(["artifact", "get", id, "proof", "--out"])
            .arg(&denied)
            .output()?
            .status
            .success()
    );
    assert!(!denied.exists());
    Ok(())
}
