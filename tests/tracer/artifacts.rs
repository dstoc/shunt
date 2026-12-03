use super::*;
use anyhow::Context;
use reqwest::blocking::Client;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use uuid::Uuid;

const USER: &str = "synthetic-test-user";
fn run(url: &str, args: &[&str]) -> Result<Value> {
    let output = cli()
        .env("SHUNT_USER_KEY", USER)
        .args(["--server", url])
        .args(args)
        .output()?;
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

#[test]
fn versions_survive_partial_upload_rollback_replacement_and_restore() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("original.sqlite");
    let (server, url) = start_server(&db, root.path())?;
    let created = run(&url, &["issue", "create", "--task", "publish evidence"])?;
    let issue = created["issue_id"].as_str().unwrap();
    let path = root.path().join("input");
    let file = path.to_str().unwrap();
    let first = vec![0xab; 65536];
    fs::write(&path, &first)?;
    let req = Uuid::new_v4().to_string();
    let upload = [
        "artifact",
        "upload",
        issue,
        "log",
        file,
        "--base-version",
        "1",
        "--request-id",
        &req,
    ];
    let v1 = run(&url, &upload)?;
    let id1 = v1["version_id"].as_str().unwrap();
    assert_eq!(run(&url, &upload)?, v1);
    let req2 = Uuid::new_v4().to_string();
    let replace = [
        "artifact",
        "upload",
        issue,
        "log",
        file,
        "--base-version",
        "2",
        "--request-id",
        &req2,
    ];
    let current = ["artifact", "current", issue, "log"];
    // Incomplete HTTP body. Close just the write half and wait for the server's response or EOF.
    let mut socket = TcpStream::connect(url.trim_start_matches("http://"))?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        socket,
        "POST /v1/issues/{issue}/artifacts?name=log&request_id={req2}&base_version=2&sha256={} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {USER}\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc",
        "0".repeat(64)
    )?;
    socket.shutdown(Shutdown::Write)?;
    let mut response = String::new();
    socket.read_to_string(&mut response)?;
    assert!(!response.starts_with("HTTP/1.1 2"));
    assert_eq!(run(&url, &current)?, v1);
    let web = Client::builder().timeout(Duration::from_secs(5)).build()?;
    let endpoint = format!("{url}/v1/issues/{issue}/artifacts");
    let params = [
        ("name", "log"),
        ("base_version", "2"),
        ("request_id", &req2),
        ("sha256", &"0".repeat(64)),
    ];
    for (body, status) in [(vec![0; 65537], 413), (vec![0; 1], 422)] {
        assert_eq!(
            web.post(&endpoint)
                .bearer_auth(USER)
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
            .bearer_auth("synthetic-test-runner")
            .send()?
            .status()
            .as_u16(),
        403
    );
    let other = run(&url, &["issue", "create", "--task", "other issue"])?;
    assert_eq!(
        web.get(format!(
            "{url}/v1/issues/{}/artifacts/{id1}",
            other["issue_id"].as_str().unwrap()
        ))
        .bearer_auth(USER)
        .send()?
        .status()
        .as_u16(),
        404
    );
    let served = web.get(download).bearer_auth(USER).send()?;
    assert_eq!(served.headers()["content-disposition"], "attachment");
    assert_eq!(served.headers()["content-type"], "application/octet-stream");
    server.stop()?;

    Connection::open(&db)?.execute_batch("CREATE TRIGGER fail_event BEFORE INSERT ON activity WHEN NEW.kind='artifact_published' BEGIN SELECT RAISE(ABORT,'fixture'); END")?;
    let (server, url) = start_server(&db, root.path())?;
    fs::write(&path, b"<html>second version</html>")?;
    assert!(run(&url, &replace).is_err());
    assert_eq!(run(&url, &current)?, v1);
    server.stop()?;
    {
        let sql = Connection::open(&db)?;
        let counts:(i64,i64,i64)=sql.query_row("SELECT (SELECT count(*) FROM artifact_blobs),(SELECT count(*) FROM artifact_versions),(SELECT version FROM issues WHERE id=?)",[issue],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        assert_eq!(counts, (1, 1, 2));
        sql.execute_batch("DROP TRIGGER fail_event")?;
    }
    let (server, url) = start_server(&db, root.path())?;
    assert!(run(&url, &upload).is_err());
    let v2 = run(&url, &replace)?;
    assert_ne!(v2["version_id"], v1["version_id"]);
    assert_eq!(run(&url, &current)?, v2);
    fs::write(&path, &first)?;
    assert_eq!(run(&url, &upload)?, v1);
    run(
        &url,
        &[
            "artifact",
            "upload",
            issue,
            "copy",
            file,
            "--base-version",
            "3",
        ],
    )?;
    server.stop()?;

    let bundle = root.path().join("bundle");
    let dest = root.path().join("restored");
    let report = maintenance("create", &[&db, &bundle])?;
    assert_eq!(maintenance("verify", &[&bundle])?, report);
    assert!(maintenance("restore", &[&bundle, &dest])?["restore"]["restore_id"].is_string());
    let restored = dest.join("shunt.sqlite");
    {
        let sql = Connection::open(&restored)?;
        let counts:(i64,i64,i64)=sql.query_row("SELECT (SELECT count(*) FROM artifact_blobs),(SELECT count(*) FROM artifact_versions),(SELECT count(*) FROM activity WHERE kind='artifact_published')",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        assert_eq!(counts, (2, 3, 3));
    }
    let (_server, url) = start_server(&restored, root.path())?;
    assert_eq!(run(&url, &current)?, v2);
    for (id, expected) in [
        (id1, first.as_slice()),
        (
            v2["version_id"].as_str().unwrap(),
            b"<html>second version</html>".as_slice(),
        ),
    ] {
        let dest = root.path().join(id);
        run(
            &url,
            &[
                "artifact",
                "download",
                issue,
                id,
                dest.to_str().context("test path")?,
            ],
        )?;
        assert_eq!(fs::read(&dest)?, expected);
    }
    Ok(())
}

#[test]
fn one_publication_wins_each_observed_issue_version() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("race.sqlite");
    let (server, url) = start_server(&db, root.path())?;
    let created = run(&url, &["issue", "create", "--task", "concurrent evidence"])?;
    let issue = created["issue_id"].as_str().unwrap();
    let endpoint = format!("{url}/v1/issues/{issue}/artifacts");
    let web = Client::builder().timeout(Duration::from_secs(5)).build()?;
    let submit = |base: i64, req: Uuid, key: &str| -> Result<(u16, Vec<u8>)> {
        let payload = b"fixture";
        let hash = hex::encode(ring::digest::digest(&ring::digest::SHA256, payload));
        let response = web
            .post(&endpoint)
            .bearer_auth(key)
            .query(&[
                ("name", "result"),
                ("base_version", &base.to_string()),
                ("request_id", &req.to_string()),
                ("sha256", &hash),
            ])
            .body(payload.as_slice())
            .send()?;
        Ok((response.status().as_u16(), response.bytes()?.to_vec()))
    };
    let request = Uuid::new_v4();
    assert_eq!(submit(1, request, "synthetic-test-runner")?.0, 403);
    let race = |base, left, right| -> Result<_> {
        let barrier = std::sync::Barrier::new(2);
        let once = |id| {
            barrier.wait();
            submit(base, id, USER)
        };
        thread::scope(|s| {
            let a = s.spawn(|| once(left));
            let b = s.spawn(|| once(right));
            Ok([a.join().unwrap()?, b.join().unwrap()?])
        })
    };
    let [first, replay] = race(1, request, request)?;
    assert_eq!(first.0, 200);
    assert_eq!(first, replay);
    let mut codes = race(2, Uuid::new_v4(), Uuid::new_v4())?.map(|(status, _)| status);
    codes.sort();
    assert_eq!(codes, [200, 409]);
    server.stop()?;
    let db = Connection::open(db)?;
    let counts:(usize,usize,usize)=db.query_row("SELECT (SELECT count(*) FROM artifact_blobs),(SELECT count(*) FROM artifact_versions),(SELECT version FROM issues WHERE id=?)",[issue],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    assert_eq!(counts, (1, 2, 3));
    Ok(())
}
