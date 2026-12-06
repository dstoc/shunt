use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use serde_json::json;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use uuid::Uuid;

const USER: &str = "sk-shu-synthetic-test-user";
const RUNNER: &str = "sk-shn-synthetic-test-runner";

fn issue(url: &str, task: &str) -> Result<String> {
    let response = cli()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .args(["issue", "create", "--title", task])
        .output()?;
    ensure!(response.status.success(), "create failed");
    let value: Value = serde_json::from_slice(&response.stdout)?;
    Ok(value["issue_id"].as_str().unwrap().into())
}

fn file(path: &str, bytes: &[u8]) -> Value {
    json!({
        "entry":{"path":path,"bytes":bytes.len(),"sha256":hex::encode(digest(&SHA256, bytes))},
        "content_base64":STANDARD.encode(bytes)
    })
}

fn snapshot(db: &Path, id: &str) -> Result<(u64, u64, u64, u64, u64)> {
    Ok(Connection::open(db)?.query_row(
        "SELECT version,
            (SELECT count(*) FROM artifact_folders),
            (SELECT count(*) FROM artifact_folder_members),
            (SELECT count(*) FROM artifact_blobs),
            (SELECT count(*) FROM activity WHERE kind='artifact_published')
         FROM issues WHERE id=?",
        [id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?)
}

#[test]
fn folder_cli_reads_exact_versions_in_the_folder_namespace() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("folder-cli.sqlite");
    let (server, url) = start_server(&db, root.path())?;
    let id = issue(&url, "folder metadata")?;
    let other = issue(&url, "another issue")?;
    let route = format!("{url}/v1/issues/{id}/folders");
    let name = "QA/Proof & notes?";
    let web = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let publish = |base: i64, files| -> Result<Value> {
        Ok(web
            .post(&route)
            .query(&json!({"name":name, "base_version":base, "request_id":Uuid::new_v4()}))
            .bearer_auth(USER)
            .json(&json!({"files":files}))
            .send()?
            .error_for_status()?
            .json()?)
    };
    let page = file("out/page.html", b"original file bytes");
    let empty = file("empty", b"");
    let first = publish(1, vec![page.clone(), empty.clone()])?;
    let recent = publish(2, vec![file("replacement", b"latest bytes")])?;
    let file_bytes = b"same-named single file";
    let file_receipt: Value = web
        .post(format!("{url}/v1/issues/{id}/artifacts"))
        .query(&json!({
            "name":name, "base_version":3, "request_id":Uuid::new_v4(),
            "sha256":hex::encode(digest(&SHA256, file_bytes))
        }))
        .bearer_auth(USER)
        .body(file_bytes.as_slice())
        .send()?
        .error_for_status()?
        .json()?;
    let invoke = |key: &str, args: &[&str]| -> Result<std::process::Output> {
        let output = cli()
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", &url)
            .args(["artifact", "folder"])
            .args(args)
            .output()?;
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(!text.contains(USER) && !text.contains(RUNNER));
            assert!(!text.contains("original file bytes"));
        }
        Ok(output)
    };
    for reference in ["default/1", id.as_str()] {
        let current = invoke(USER, &["current", reference, name])?;
        assert!(current.status.success(), "{current:?}");
        assert_eq!(serde_json::from_slice::<Value>(&current.stdout)?, recent);
    }
    let first_id = first["version_id"].as_str().unwrap();
    let shown = invoke(USER, &["show", &id, first_id, "--json"])?;
    assert!(shown.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&shown.stdout)?,
        json!([empty["entry"], page["entry"]])
    );
    let help = invoke(USER, &["show", "--help"])?;
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout)?;
    assert!(help.contains("type FolderManifest = Array<Entry>;"));
    assert!(help.contains("bytes: number"));
    let plain = invoke(USER, &["show", "default/1", first_id])?;
    assert!(plain.status.success());
    let text = String::from_utf8(plain.stdout)?;
    assert!(text.starts_with("PATH\tBYTES\tSHA-256\nempty\t0\t"));
    assert!(text.contains("out/page.html\t19\t"));
    assert!(!text.contains("replacement"));
    let out = root.path().join("saved-proof");
    let downloaded = download(&url, USER, "default/1", first_id, &out)?;
    assert!(downloaded.status.success(), "{downloaded:?}");
    assert!(downloaded.stdout.is_empty());
    assert_eq!(fs::read(out.join("out/page.html"))?, b"original file bytes");
    assert_eq!(fs::read(out.join("empty"))?, b"");
    assert!(!out.join("replacement").exists());

    let existing_file = root.path().join("existing-file");
    fs::write(&existing_file, b"keep me")?;
    let link = root.path().join("linked-proof");
    std::os::unix::fs::symlink(&out, &link)?;
    let dangling = root.path().join("dangling-proof");
    let unused = root.path().join("unused");
    std::os::unix::fs::symlink(&unused, &dangling)?;
    for existing in [&out, &link, &dangling, &existing_file] {
        let refused = download(&url, USER, &id, first_id, existing)?;
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("destination already exists"));
    }
    assert_eq!(fs::read_link(&link)?, out);
    assert_eq!(fs::read_link(&dangling)?, unused);
    assert!(!unused.exists());
    assert_eq!(fs::read(&existing_file)?, b"keep me");
    assert_eq!(fs::read(out.join("out/page.html"))?, b"original file bytes");
    for (key, scope, error) in [
        (USER, other.as_str(), "HTTP 404"),
        (RUNNER, id.as_str(), "HTTP 403"),
    ] {
        let denied = download(&url, key, scope, first_id, &unused)?;
        assert!(!denied.status.success() && denied.stdout.is_empty());
        assert!(String::from_utf8_lossy(&denied.stderr).contains(error));
        assert!(!unused.exists());
    }
    for (suffix, query) in [
        (String::new(), ("name", name)),
        (format!("/{first_id}"), ("name", name)),
        (format!("/{first_id}/member"), ("path", "out/page.html")),
    ] {
        let get = |project: &str, key: &str| -> Result<_> {
            Ok(web
                .get(format!(
                    "{url}/v1/projects/{project}/issues/{id}/folders{suffix}"
                ))
                .query(&[query])
                .bearer_auth(key)
                .send()?)
        };
        assert_eq!(get("unknown-project", USER)?.status(), 404);
        assert_eq!(get("unknown-project", RUNNER)?.status(), 403);
        assert_eq!(get("default", RUNNER)?.status(), 403);
        let accepted = get("default", USER)?.error_for_status()?;
        if suffix.ends_with("/member") {
            assert_eq!(accepted.bytes()?.as_ref(), b"original file bytes");
        }
    }
    let file_id = file_receipt["version_id"].as_str().unwrap();
    for (key, args, error) in [
        (USER, &["current", &id, "missing"][..], "HTTP 404"),
        (USER, &["show", &id, file_id][..], "HTTP 404"),
        (USER, &["show", &other, first_id][..], "HTTP 404"),
        (RUNNER, &["current", &id, name][..], "HTTP 403"),
        (RUNNER, &["show", &id, first_id][..], "HTTP 403"),
    ] {
        let denied = invoke(key, args)?;
        assert!(!denied.status.success() && denied.stdout.is_empty());
        assert!(String::from_utf8_lossy(&denied.stderr).contains(error));
    }
    server.stop()?;
    assert_eq!(snapshot(&db, &id)?, (4, 2, 3, 4, 3));
    Ok(())
}

fn download(
    url: &str,
    key: &str,
    issue: &str,
    version: &str,
    out: &Path,
) -> Result<std::process::Output> {
    Ok(cli()
        .env("SHUNT_API_KEY", key)
        .env("SHUNT_SERVER", url)
        .args(["artifact", "folder", "download", issue, version, "--out"])
        .arg(out)
        .output()?)
}

#[test]
fn folder_cli_uploads_and_replays_an_exact_directory() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    fs::create_dir_all(source.join("out"))?;
    let member = source.join("out/page.html");
    let original = b"<html>fixture</html>\0\xff";
    fs::write(&member, original)?;
    fs::write(source.join("empty"), b"")?;

    let db = root.path().join("fixture.sqlite");
    let (server, url) = start_server(&db, root.path())?;
    let id = issue(&url, "upload a directory")?;
    let first = Uuid::new_v4().to_string();
    let second = Uuid::new_v4().to_string();
    let upload = |key, issue, directory: &Path, base, request| {
        cli()
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", &url)
            .args(["artifact", "folder", "upload", issue, "proof"])
            .arg(directory)
            .args(["--base-version", base, "--request-id", request])
            .output()
    };
    let accepted = |output: std::process::Output| -> Result<Value> {
        assert!(output.status.success(), "{output:?}");
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let a = accepted(upload(USER, "1", &source, "1", &first)?)?;
    let a_id = a["version_id"].as_str().unwrap();
    assert_eq!(a["issue_version"], 2);

    fs::write(&member, b"replacement")?;
    for (key, base, error) in [(USER, "1", "HTTP 409"), (RUNNER, "2", "HTTP 403")] {
        let refused = upload(key, &id, &source, base, &second)?;
        assert!(!refused.status.success() && refused.stdout.is_empty());
        assert!(String::from_utf8_lossy(&refused.stderr).contains(error));
    }

    let reject_source = |path: &Path, error: &str| -> Result<()> {
        let refused = upload(USER, &id, path, "2", &second)?;
        assert!(!refused.status.success() && refused.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains(error), "{stderr}");
        Ok(())
    };
    let link = source.join("link");
    std::os::unix::fs::symlink(&member, &link)?;
    reject_source(&source, "no symlinks")?;
    fs::remove_file(link)?;
    let linked_root = root.path().join("linked-root");
    std::os::unix::fs::symlink(&source, &linked_root)?;
    reject_source(&linked_root.join("out"), "without following symlinks")?;

    let empty = source.join("empty-dir");
    fs::create_dir(&empty)?;
    reject_source(&source, "empty source directory")?;
    fs::remove_dir(empty)?;
    let socket = source.join("socket");
    let listener = std::os::unix::net::UnixListener::bind(&socket)?;
    reject_source(&source, "must be a regular file or directory")?;
    drop(listener);
    fs::remove_file(socket)?;
    let oversized = source.join("oversized");
    fs::File::create(&oversized)?.set_len(64 * 1024 + 1)?;
    reject_source(&source, "exceeds folder byte limits")?;
    fs::remove_file(oversized)?;
    let current = cli()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args(["artifact", "folder", "current", &id, "proof"])
        .output()?;
    assert_eq!(accepted(current)?, a);

    let b = accepted(upload(USER, &id, &source, "2", &second)?)?;
    assert_eq!(b["issue_version"], 3);
    assert_ne!(a["version_id"], b["version_id"]);
    fs::write(&member, original)?;
    assert_eq!(accepted(upload(USER, &id, &source, "1", &first)?)?, a);
    let out = root.path().join("download");
    accepted_download(&url, &id, a_id, &out)?;
    assert_eq!(fs::read(out.join("out/page.html"))?, original);
    assert!(fs::read(out.join("empty"))?.is_empty());
    let out = root.path().join("updated");
    accepted_download(&url, &id, b["version_id"].as_str().unwrap(), &out)?;
    assert_eq!(fs::read(out.join("out/page.html"))?, b"replacement");
    server.stop()?;
    assert_eq!(snapshot(&db, &id)?, (3, 2, 4, 3, 2));
    Ok(())
}

fn accepted_download(url: &str, issue: &str, version: &str, out: &Path) -> Result<()> {
    let result = download(url, USER, issue, version, out)?;
    assert!(result.status.success(), "{result:?}");
    Ok(())
}

#[test]
fn folder_download_rejects_invalid_manifest_or_member_without_publishing() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("source.sqlite");
    let (server, url) = start_server(&source, root.path())?;
    let id = issue(&url, "folder transfer failure")?;
    let receipt: Value = reqwest::blocking::Client::new()
        .post(format!("{url}/v1/issues/{id}/folders"))
        .query(&json!({"name":"proof", "base_version":1, "request_id":Uuid::new_v4()}))
        .bearer_auth(USER)
        .json(&json!({"files":[file("first", b"first"),file("second", b"second")]}))
        .send()?
        .error_for_status()?
        .json()?;
    let version = receipt["version_id"].as_str().unwrap();
    server.stop()?;

    let parent = root.path().join("downloads");
    fs::create_dir(&parent)?;
    let target = parent.join("proof");
    for (label, change, reason) in [
        (
            "incomplete",
            "DELETE FROM artifact_folder_members WHERE folder=? AND path='second'",
            "Shunt request did not receive a complete acknowledgement",
        ),
        (
            "path",
            "UPDATE artifact_folder_members SET path='../escaped' WHERE folder=? AND path='second'",
            "Shunt request did not receive a complete acknowledgement",
        ),
        (
            "hash",
            "UPDATE artifact_blobs SET content=zeroblob(length(content)) WHERE sha256=(
            SELECT sha256 FROM artifact_folder_members WHERE folder=? AND path='second')",
            "folder member SHA-256 mismatch",
        ),
        (
            "oversized",
            "UPDATE artifact_blobs SET content=zeroblob(length(content)+1) WHERE sha256=(
            SELECT sha256 FROM artifact_folder_members WHERE folder=? AND path='second')",
            "Shunt response exceeds 6 bytes",
        ),
        (
            "missing",
            "DELETE FROM artifact_blobs WHERE sha256=(
            SELECT sha256 FROM artifact_folder_members WHERE folder=? AND path='second')",
            "HTTP 404",
        ),
    ] {
        let image = root.path().join(format!("{label}.sqlite"));
        fs::copy(&source, &image)?;
        {
            let db = Connection::open(&image)?;
            // Supply malformed responses from a disposable image. The
            // missing-member case deliberately breaks the blob reference.
            db.pragma_update(None, "foreign_keys", false)?;
            assert_eq!(db.execute(change, [version])?, 1);
        }
        let (server, url) = start_server(&image, root.path())?;
        let invalid_manifest = matches!(label, "path" | "incomplete");
        if invalid_manifest {
            let manifest = reqwest::blocking::Client::new()
                .get(format!("{url}/v1/issues/{id}/folders/{version}"))
                .bearer_auth(USER)
                .send()?;
            assert_eq!(manifest.status(), 500, "{label}");
        }
        let failed = download(&url, USER, &id, version, &target)?;
        assert!(
            !failed.status.success() && failed.stdout.is_empty(),
            "{failed:?}"
        );
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(stderr.contains(reason), "{label}: {stderr}");
        if !invalid_manifest {
            assert!(stderr.contains("folder member \"second\""), "{stderr}");
        }
        assert!(!target.exists());
        assert_eq!(fs::read_dir(&parent)?.count(), 0);
        server.stop()?;
    }
    Ok(())
}

#[test]
fn folder_versions_publish_atomically_replay_and_restore() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let db = root.join("fixture.sqlite");
    let web = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let (server, url) = start_server(&db, root)?;
    let id = issue(&url, "folder evidence")?;
    let other = issue(&url, "separate issue")?;
    let route = format!("/v1/issues/{id}/folders");
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let html = b"<html>fixture</html>\x00\xff";
    let a = json!({"files":[file("out/page.html", html),file("data/copy", html)]});
    let b = json!({"files":[file("out/page.html", b"revised version")]});
    let qualified = format!("/v1/projects/default/issues/{id}/folders");
    let wrong_project = format!("/v1/projects/sibling/issues/{id}/folders");
    let post_to = |url: &str, path: &str, base: u32, request: Uuid, body: &Value, key: &str| {
        web.post(format!("{url}{path}"))
            .query(&[
                ("name", "proof"),
                ("base_version", &base.to_string()),
                ("request_id", &request.to_string()),
            ])
            .bearer_auth(key)
            .json(body)
            .send()
    };
    let post = |url: &str, base: u32, request: Uuid, body: &Value, key: &str| {
        post_to(url, &route, base, request, body, key)
    };
    let current = |url: &str| {
        web.get(format!("{url}{route}"))
            .query(&[("name", "proof")])
            .bearer_auth(USER)
            .send()?
            .error_for_status()?
            .json::<Value>()
    };
    assert_eq!(post(&url, 1, first, &a, RUNNER)?.status(), 403);
    assert_eq!(
        post_to(&url, &qualified, 1, first, &a, RUNNER)?.status(),
        403
    );
    let a_receipt = post_to(&url, &qualified, 1, first, &a, USER)?
        .error_for_status()?
        .json::<Value>()?;
    assert_eq!(
        post_to(&url, &wrong_project, 1, first, &a, USER)?.status(),
        404
    );
    assert_eq!(
        post(&url, 1, first, &a, USER)?
            .error_for_status()?
            .json::<Value>()?,
        a_receipt
    );
    let a_id = a_receipt["version_id"].as_str().unwrap();
    assert_eq!(a_receipt["issue_version"], 2);
    let a_manifest = web
        .get(format!("{url}{route}/{a_id}"))
        .bearer_auth(USER)
        .send()?
        .error_for_status()?
        .json::<Value>()?;
    assert_eq!(
        a_manifest,
        json!([a["files"][1]["entry"], a["files"][0]["entry"]])
    );
    let a_member = |url: &str, key: &str| {
        web.get(format!("{url}{route}/{a_id}/member"))
            .query(&[("path", "out/page.html")])
            .bearer_auth(key)
            .send()
    };
    let served = a_member(&url, USER)?.error_for_status()?;
    assert_eq!(served.headers()["content-disposition"], "attachment");
    assert_eq!(served.headers()["content-type"], "application/octet-stream");
    assert_eq!(served.headers()["x-content-type-options"], "nosniff");
    assert_eq!(served.bytes()?.as_ref(), html);
    assert_eq!(a_member(&url, RUNNER)?.status(), 403);
    assert_eq!(
        web.get(format!("{url}/v1/issues/{other}/folders/{a_id}/member"))
            .query(&[("path", "out/page.html")])
            .bearer_auth(USER)
            .send()?
            .status(),
        404
    );
    let mut socket = TcpStream::connect(url.trim_start_matches("http://"))?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        socket,
        "POST {route}?name=proof&base_version=2&request_id={second} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {USER}\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n{{\"files\":[{}",
        b["files"][0]
    )?;
    socket.shutdown(Shutdown::Write)?;
    let mut partial = String::new();
    socket.read_to_string(&mut partial)?;
    assert!(!partial.starts_with("HTTP/1.1 2"));
    let mut bad = b.clone();
    bad["files"][0]["entry"]["sha256"] = json!("0".repeat(64));
    assert_eq!(post(&url, 2, second, &bad, USER)?.status(), 422);
    assert_eq!(
        web.post(format!(
            "{url}{qualified}?name=proof&base_version=2&request_id={second}"
        ))
        .bearer_auth(USER)
        .body(vec![b' '; 512 * 1024 + 1])
        .send()?
        .status(),
        413
    );
    assert_eq!(post(&url, 1, second, &b, USER)?.status(), 409);
    assert_eq!(current(&url)?, a_receipt);
    server.stop()?;
    assert_eq!(snapshot(&db, &id)?, (2, 1, 2, 1, 1));

    Connection::open(&db)?.execute_batch(
        "CREATE TRIGGER reject_publication BEFORE INSERT ON activity WHEN NEW.kind='artifact_published'
         BEGIN SELECT RAISE(ABORT,'fixture'); END",
    )?;
    let (server, url) = start_server(&db, root)?;
    assert_eq!(post(&url, 2, second, &b, USER)?.status(), 500);
    assert_eq!(current(&url)?, a_receipt);
    server.stop()?;
    assert_eq!(snapshot(&db, &id)?, (2, 1, 2, 1, 1));
    Connection::open(&db)?.execute_batch("DROP TRIGGER reject_publication")?;

    let (server, url) = start_server(&db, root)?;
    let b_receipt = post(&url, 2, second, &b, USER)?
        .error_for_status()?
        .json::<Value>()?;
    assert_eq!(b_receipt["issue_version"], 3);
    assert_eq!(post(&url, 2, second, &a, USER)?.status(), 409);
    let reordered = json!({"files":[a["files"][1],a["files"][0]]});
    assert_eq!(
        post(&url, 1, first, &reordered, USER)?
            .error_for_status()?
            .json::<Value>()?,
        a_receipt
    );
    assert_eq!(current(&url)?, b_receipt);
    server.stop()?;
    assert_eq!(snapshot(&db, &id)?, (3, 2, 3, 2, 2));

    let bundle = root.join("bundle");
    let restored = root.join("restored");
    let schema = |path: &Path| -> rusqlite::Result<u32> {
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?
            .pragma_query_value(None, "user_version", |row| row.get(0))
    };
    let report = maintenance("create", &[&db, &bundle])?;
    assert_eq!(report["schema"], schema(&db)?);
    assert_eq!(maintenance("verify", &[&bundle])?, report);
    let restored_report = maintenance("restore", &[&bundle, &restored])?;
    assert_eq!(restored_report["schema"], report["schema"]);
    assert_eq!(
        restored_report["schema"],
        schema(&restored.join("shunt.sqlite"))?
    );
    assert!(restored_report["restore"]["restore_id"].is_string());
    let (server, url) = start_server(&restored.join("shunt.sqlite"), root)?;
    assert_eq!(current(&url)?, b_receipt);
    assert_eq!(
        a_member(&url, USER)?.error_for_status()?.bytes()?.as_ref(),
        html
    );
    let b_id = b_receipt["version_id"].as_str().unwrap();
    assert_eq!(
        web.get(format!("{url}{route}/{b_id}/member"))
            .query(&[("path", "out/page.html")])
            .bearer_auth(USER)
            .send()?
            .error_for_status()?
            .bytes()?
            .as_ref(),
        b"revised version"
    );
    assert_eq!(
        post(&url, 1, first, &a, USER)?
            .error_for_status()?
            .json::<Value>()?,
        a_receipt
    );
    server.stop()?;

    // Make an internally inconsistent copy and recalculate its outer checksum.
    let bundled_db = bundle.join("shunt.sqlite");
    let damaged = Connection::open(&bundled_db)?;
    damaged.execute(
        "DELETE FROM artifact_folder_members WHERE folder=? AND path='data/copy'",
        [a_id],
    )?;
    drop(damaged);
    let manifest_path = bundle.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    let bytes = fs::read(&bundled_db)?;
    manifest["bytes"] = json!(bytes.len());
    manifest["sha256"] = json!(hex::encode(digest(&SHA256, &bytes)));
    fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
    let discarded = root.join("discarded");
    for error in [
        maintenance("create", &[&bundled_db, &discarded]).unwrap_err(),
        maintenance("verify", &[&bundle]).unwrap_err(),
        maintenance("restore", &[&bundle, &discarded]).unwrap_err(),
    ] {
        assert!(
            error
                .to_string()
                .contains("folder manifest SHA-256 mismatch"),
            "{error}"
        );
    }
    assert!(!discarded.exists());
    Ok(())
}

#[test]
fn file_and_folder_publishers_share_the_issue_version() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("fixture.sqlite");
    let (server, url) = start_server(&db, root.path())?;
    let id = issue(&url, "concurrent publications")?;
    let web = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let barrier = std::sync::Barrier::new(2);
    let mut statuses = thread::scope(|scope| -> Result<[u16; 2]> {
        let single = scope.spawn(|| -> Result<u16> {
            let query = json!({
                "name":"proof", "base_version":1,"request_id":Uuid::new_v4(),
                "sha256":hex::encode(digest(&SHA256, b"file"))
            });
            barrier.wait();
            Ok(web
                .post(format!("{url}/v1/issues/{id}/artifacts"))
                .query(&query)
                .bearer_auth(USER)
                .body("file")
                .send()?
                .status()
                .as_u16())
        });
        let query = json!({"name":"proof","base_version":1,"request_id":Uuid::new_v4()});
        barrier.wait();
        let folder = web
            .post(format!("{url}/v1/issues/{id}/folders"))
            .query(&query)
            .bearer_auth(USER)
            .json(&json!({"files":[file("proof", b"folder")]}))
            .send()?
            .status()
            .as_u16();
        Ok([single.join().unwrap()?, folder])
    })?;
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409]);
    server.stop()?;
    let (issue_version, folders, members, blobs, events) = snapshot(&db, &id)?;
    assert_eq!((issue_version, blobs, events), (2, 1, 1));
    let files: u64 =
        Connection::open(&db)?.query_row("SELECT count(*) FROM artifact_versions", [], |row| {
            row.get(0)
        })?;
    assert_eq!(folders + files, 1);
    assert_eq!(members, folders);
    Ok(())
}
