use super::deployment::{NamedInstance, maintenance, success};
use super::restore::stop_server;
use super::*;
use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};

fn artifact_cli(instance: &NamedInstance, key: &str) -> Command {
    let mut cmd = instance.cli();
    cmd.env("SHUNT_API_KEY", key)
        .env("SHUNT_PROJECT", "work/default");
    cmd
}

fn issue(instance: &NamedInstance, title: &str) -> String {
    instance.issue(&["create", "--title", title])["issue_id"]
        .as_str()
        .unwrap()
        .into()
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
fn artifact_cli_reads_one_file_folder_file_history() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let db = instance.database();
    let url = instance.url.as_str();
    let id = issue(&instance, "folder metadata");
    let other = issue(&instance, "another issue");
    let route = format!("{url}/v1/projects/default/issues/{id}/folders");
    let name = "QA/Proof & notes?";
    let web = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let publish = |base: i64, files| -> Result<Value> {
        Ok(web
            .post(&route)
            .query(&json!({"name":name, "base_version":base, "request_id":Uuid::new_v4()}))
            .bearer_auth(instance.owner.as_str())
            .json(&json!({"files":files}))
            .send()?
            .error_for_status()?
            .json()?)
    };
    let page = file("out/page.html", b"original file bytes");
    let empty = file("empty", b"");
    let publish_file = |base, file_bytes: &[u8]| -> Result<Value> {
        Ok(web
            .post(format!("{url}/v1/projects/default/issues/{id}/artifacts"))
            .query(&json!({
                "name":name, "base_version":base, "request_id":Uuid::new_v4(),
                "sha256":hex::encode(digest(&SHA256, file_bytes))
            }))
            .bearer_auth(instance.owner.as_str())
            .body(file_bytes.to_vec())
            .send()?
            .error_for_status()?
            .json()?)
    };
    let first = publish_file(1, b"first ordinary file")?;
    let middle = publish(2, vec![page.clone(), empty.clone()])?;
    assert_eq!(middle["version"], 2);
    let version_id = middle["version_id"].as_str().unwrap();
    let invoke = |key: &str, args: &[&str]| -> Result<std::process::Output> {
        let output = artifact_cli(&instance, key)
            .arg("artifact")
            .args(args)
            .output()?;
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(!text.contains(&instance.owner) && !text.contains(RUNNER));
            assert!(!text.contains("original file bytes"));
        }
        Ok(output)
    };
    let folder_list = invoke(instance.owner.as_str(), &["list", &id, "--json"])?;
    let folder_list: Value = serde_json::from_slice(&folder_list.stdout)?;
    assert_eq!(folder_list["items"][0]["kind"], "folder");
    assert_eq!(folder_list["items"][0]["version"], 2);
    assert!(folder_list["items"][0].get("manifest").is_none());
    let folder_current = invoke(instance.owner.as_str(), &["current", &id, name])?;
    let folder_current: Value = serde_json::from_slice(&folder_current.stdout)?;
    assert_eq!(folder_current["kind"], "folder");
    assert_eq!(folder_current["version_id"], version_id);
    assert!(folder_current.get("manifest").is_none());
    let latest = publish_file(3, b"latest ordinary file")?;
    assert_eq!(first["version"], 1);
    assert_eq!(latest["version"], 3);
    for reference in ["work/default/1", id.as_str()] {
        let current = invoke(instance.owner.as_str(), &["current", reference, name])?;
        assert!(current.status.success(), "{current:?}");
        let current: Value = serde_json::from_slice(&current.stdout)?;
        assert_eq!(current["version_id"], latest["version_id"]);
        assert_eq!(current["version"], 3);
        assert_eq!(current["kind"], "file");
    }
    let shown = invoke(instance.owner.as_str(), &["show", &id, name, "--json"])?;
    assert!(shown.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&shown.stdout)?["history"][0]["manifest"],
        json!([empty["entry"], page["entry"]])
    );
    let listed = invoke(instance.owner.as_str(), &["list", &id, "--json"])?;
    let listed: Value = serde_json::from_slice(&listed.stdout)?;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    assert_eq!(listed["items"][0]["version_id"], latest["version_id"]);
    let help = invoke(instance.owner.as_str(), &["show", "--help"])?;
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout)?;
    assert!(help.contains("manifest?: Array<Entry>"));
    assert!(help.contains("bytes: number"));
    let plain = invoke(instance.owner.as_str(), &["show", "work/default/1", name])?;
    assert!(plain.status.success());
    let text = String::from_utf8(plain.stdout)?;
    assert!(text.contains("  PATH\tBYTES\tSHA-256\n  empty\t0\t"));
    assert!(text.contains("out/page.html\t19\t"));
    assert!(!text.contains("replacement"));
    let out = root.path().join("saved-proof");
    let downloaded = download(
        &instance,
        instance.owner.as_str(),
        "work/default/1",
        name,
        "2",
        &out,
    )?;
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
        let refused = download(&instance, instance.owner.as_str(), &id, name, "2", existing)?;
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("destination already exists"));
    }
    assert_eq!(fs::read_link(&link)?, out);
    assert_eq!(fs::read_link(&dangling)?, unused);
    assert!(!unused.exists());
    assert_eq!(fs::read(&existing_file)?, b"keep me");
    assert_eq!(fs::read(out.join("out/page.html"))?, b"original file bytes");
    for (key, scope, error) in [
        (instance.owner.as_str(), other.as_str(), "HTTP 404"),
        (RUNNER, id.as_str(), "HTTP 403"),
    ] {
        let denied = download(&instance, key, scope, name, "2", &unused)?;
        assert!(!denied.status.success() && denied.stdout.is_empty());
        assert!(String::from_utf8_lossy(&denied.stderr).contains(error));
        assert!(!unused.exists());
    }
    for (suffix, query) in [
        (String::new(), ("name", name)),
        (format!("/{version_id}"), ("name", name)),
        (format!("/{version_id}/member"), ("path", "out/page.html")),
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
        assert_eq!(
            get("unknown-project", instance.owner.as_str())?.status(),
            404
        );
        assert_eq!(get("unknown-project", RUNNER)?.status(), 403);
        assert_eq!(get("default", RUNNER)?.status(), 403);
        let accepted = get("default", instance.owner.as_str())?.error_for_status()?;
        if suffix.ends_with("/member") {
            assert_eq!(accepted.bytes()?.as_ref(), b"original file bytes");
        }
    }
    let rejected = download(&instance, instance.owner.as_str(), &id, name, "4", &unused)?;
    assert!(!rejected.status.success() && !unused.exists());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("HTTP 404"));
    let earlier = root.path().join("earlier-file");
    assert!(
        download(&instance, instance.owner.as_str(), &id, name, "1", &earlier)?
            .status
            .success()
    );
    assert_eq!(fs::read(&earlier)?, b"first ordinary file");
    let current_file = root.path().join("current-file");
    assert!(
        invoke(
            instance.owner.as_str(),
            &["get", &id, name, "--out", current_file.to_str().unwrap()]
        )?
        .status
        .success()
    );
    assert_eq!(fs::read(&current_file)?, b"latest ordinary file");
    for (key, args, error) in [
        (
            instance.owner.as_str(),
            &["current", &id, "missing"][..],
            "HTTP 404",
        ),
        (
            instance.owner.as_str(),
            &["show", &id, "missing"][..],
            "HTTP 404",
        ),
        (
            instance.owner.as_str(),
            &["show", &other, name][..],
            "HTTP 404",
        ),
        (RUNNER, &["current", &id, name][..], "HTTP 403"),
        (RUNNER, &["show", &id, name][..], "HTTP 403"),
    ] {
        let denied = invoke(key, args)?;
        assert!(!denied.status.success() && denied.stdout.is_empty());
        assert!(String::from_utf8_lossy(&denied.stderr).contains(error));
    }
    stop_server(server);
    assert_eq!(snapshot(&db, &id)?, (4, 1, 2, 4, 3));
    Ok(())
}

fn download(
    instance: &NamedInstance,
    key: &str,
    issue: &str,
    name: &str,
    version: &str,
    out: &Path,
) -> Result<std::process::Output> {
    Ok(artifact_cli(instance, key)
        .args([
            "artifact",
            "get",
            issue,
            name,
            "--version",
            version,
            "--out",
        ])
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

    let (server, instance) = NamedInstance::start(root.path(), "work");
    let db = instance.database();
    let id = issue(&instance, "upload a directory");
    let first = Uuid::new_v4().to_string();
    let second = Uuid::new_v4().to_string();
    let upload = |key, issue, directory: &Path, base, request| {
        artifact_cli(&instance, key)
            .args(["artifact", "attach", issue, "proof", "--folder"])
            .arg(directory)
            .args(["--base-version", base, "--request-id", request])
            .output()
    };
    let accepted = |output: std::process::Output| -> Result<Value> {
        assert!(output.status.success(), "{output:?}");
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let a = accepted(upload(instance.owner.as_str(), "1", &source, "1", &first)?)?;
    assert_eq!(a["issue_version"], 2);

    fs::write(&member, b"replacement")?;
    for (key, base, error) in [
        (instance.owner.as_str(), "1", "HTTP 409"),
        (RUNNER, "2", "--folder is unavailable with this credential"),
    ] {
        let refused = upload(key, &id, &source, base, &second)?;
        assert!(!refused.status.success() && refused.stdout.is_empty());
        assert!(String::from_utf8_lossy(&refused.stderr).contains(error));
    }

    let reject_source = |path: &Path, error: &str| -> Result<()> {
        let refused = upload(instance.owner.as_str(), &id, path, "2", &second)?;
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
    let oversized = source.join("oversized");
    fs::File::create(&oversized)?.set_len(64 * 1024 + 1)?;
    reject_source(&source, "exceeds folder byte limits")?;
    fs::remove_file(oversized)?;
    let current = artifact_cli(&instance, &instance.owner)
        .args(["artifact", "current", &id, "proof"])
        .output()?;
    let current = accepted(current)?;
    assert_eq!(current["version_id"], a["version_id"]);
    assert_eq!(current["version"], 1);

    let b = accepted(upload(instance.owner.as_str(), &id, &source, "2", &second)?)?;
    assert_eq!(b["issue_version"], 3);
    assert_ne!(a["version_id"], b["version_id"]);
    fs::write(&member, original)?;
    assert_eq!(
        accepted(upload(instance.owner.as_str(), &id, &source, "1", &first)?)?,
        a
    );
    let out = root.path().join("download");
    accepted_download(&instance, &id, "1", &out)?;
    assert_eq!(fs::read(out.join("out/page.html"))?, original);
    assert!(fs::read(out.join("empty"))?.is_empty());
    let out = root.path().join("updated");
    accepted_download(&instance, &id, "2", &out)?;
    assert_eq!(fs::read(out.join("out/page.html"))?, b"replacement");
    stop_server(server);
    assert_eq!(snapshot(&db, &id)?, (3, 2, 4, 3, 2));
    Ok(())
}

#[test]
fn folder_cli_rejects_unix_socket() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    fs::create_dir(&source)?;
    let _socket = std::os::unix::net::UnixListener::bind(source.join("socket"))?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let id = issue(&instance, "Reject a non-file member");
    let output = artifact_cli(&instance, &instance.owner)
        .args([
            "artifact",
            "attach",
            &id,
            "proof",
            "--base-version",
            "1",
            "--folder",
        ])
        .arg(&source)
        .output()?;
    assert!(
        !output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("must be a regular file or directory"),
        "{stderr}"
    );
    stop_server(server);
    assert_eq!(snapshot(&instance.database(), &id)?, (1, 0, 0, 0, 0));
    Ok(())
}

fn accepted_download(
    instance: &NamedInstance,
    issue: &str,
    version: &str,
    out: &Path,
) -> Result<()> {
    let result = download(instance, &instance.owner, issue, "proof", version, out)?;
    assert!(result.status.success(), "{result:?}");
    Ok(())
}

#[test]
fn folder_download_rejects_invalid_manifest_or_member_without_publishing() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let source = instance.database();
    let url = instance.url.as_str();
    let id = issue(&instance, "folder transfer failure");
    let receipt: Value = reqwest::blocking::Client::new()
        .post(format!("{url}/v1/projects/default/issues/{id}/folders"))
        .query(&json!({"name":"proof", "base_version":1, "request_id":Uuid::new_v4()}))
        .bearer_auth(instance.owner.as_str())
        .json(&json!({"files":[file("first", b"first"),file("second", b"second")]}))
        .send()?
        .error_for_status()?
        .json()?;
    let version = receipt["version_id"].as_str().unwrap();
    stop_server(server);

    let parent = root.path().join("downloads");
    fs::create_dir(&parent)?;
    let target = parent.join("proof");
    let clean = fs::read(&source)?;
    let mut instance = instance;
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
        fs::write(&source, &clean)?;
        {
            let db = Connection::open(&source)?;
            // Supply malformed responses from a disposable image. The
            // missing-member case deliberately breaks the blob reference.
            db.pragma_update(None, "foreign_keys", false)?;
            assert_eq!(db.execute(change, [version])?, 1);
        }
        let (server, running) = instance.reopen();
        instance = running;
        let url = instance.url.as_str();
        let invalid_manifest = matches!(label, "path" | "incomplete");
        if invalid_manifest {
            let manifest = reqwest::blocking::Client::new()
                .get(format!(
                    "{url}/v1/projects/default/issues/{id}/folders/{version}"
                ))
                .bearer_auth(instance.owner.as_str())
                .send()?;
            assert_eq!(manifest.status(), 500, "{label}");
        }
        let failed = download(
            &instance,
            instance.owner.as_str(),
            &id,
            "proof",
            "1",
            &target,
        )?;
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
        stop_server(server);
    }
    Ok(())
}

#[test]
fn folder_versions_publish_atomically_replay_and_restore() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let web = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let (server, instance) = NamedInstance::start(root, "work");
    let db = instance.database();
    let url = instance.url.as_str();
    let id = issue(&instance, "folder evidence");
    let other = issue(&instance, "separate issue");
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
    let current = |url: &str, owner: &str| {
        web.get(format!("{url}{route}"))
            .query(&[("name", "proof")])
            .bearer_auth(owner)
            .send()?
            .error_for_status()?
            .json::<Value>()
    };
    assert_eq!(post(url, 1, first, &a, RUNNER)?.status(), 403);
    assert_eq!(
        post_to(url, &qualified, 1, first, &a, RUNNER)?.status(),
        403
    );
    let a_receipt = post_to(url, &qualified, 1, first, &a, instance.owner.as_str())?
        .error_for_status()?
        .json::<Value>()?;
    assert_eq!(
        post_to(url, &wrong_project, 1, first, &a, instance.owner.as_str())?.status(),
        404
    );
    assert_eq!(
        post(url, 1, first, &a, instance.owner.as_str())?
            .error_for_status()?
            .json::<Value>()?,
        a_receipt
    );
    let a_id = a_receipt["version_id"].as_str().unwrap();
    assert_eq!(a_receipt["issue_version"], 2);
    let a_manifest = web
        .get(format!("{url}{route}/{a_id}"))
        .bearer_auth(instance.owner.as_str())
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
    let served = a_member(url, instance.owner.as_str())?.error_for_status()?;
    assert_eq!(served.headers()["content-disposition"], "attachment");
    assert_eq!(served.headers()["content-type"], "application/octet-stream");
    assert_eq!(served.headers()["x-content-type-options"], "nosniff");
    assert_eq!(served.bytes()?.as_ref(), html);
    assert_eq!(a_member(url, RUNNER)?.status(), 403);
    assert_eq!(
        web.get(format!("{url}/v1/issues/{other}/folders/{a_id}/member"))
            .query(&[("path", "out/page.html")])
            .bearer_auth(instance.owner.as_str())
            .send()?
            .status(),
        404
    );
    let mut socket = TcpStream::connect(instance.origin.trim_start_matches("http://"))?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        socket,
        "POST /instances/work{qualified}?name=proof&base_version=2&request_id={second} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n{{\"files\":[{}",
        instance.owner, b["files"][0]
    )?;
    socket.shutdown(Shutdown::Write)?;
    let mut partial = String::new();
    socket.read_to_string(&mut partial)?;
    assert!(!partial.starts_with("HTTP/1.1 2"));
    let mut bad = b.clone();
    bad["files"][0]["entry"]["sha256"] = json!("0".repeat(64));
    assert_eq!(
        post(url, 2, second, &bad, instance.owner.as_str())?.status(),
        422
    );
    assert_eq!(
        web.post(format!(
            "{url}{qualified}?name=proof&base_version=2&request_id={second}"
        ))
        .bearer_auth(instance.owner.as_str())
        .body(vec![b' '; 512 * 1024 + 1])
        .send()?
        .status(),
        413
    );
    assert_eq!(
        post(url, 1, second, &b, instance.owner.as_str())?.status(),
        409
    );
    assert_eq!(current(url, &instance.owner)?, a_receipt);
    stop_server(server);
    assert_eq!(snapshot(&db, &id)?, (2, 1, 2, 1, 1));

    Connection::open(&db)?.execute_batch(
        "CREATE TRIGGER reject_publication BEFORE INSERT ON activity WHEN NEW.kind='artifact_published'
         BEGIN SELECT RAISE(ABORT,'fixture'); END",
    )?;
    let (server, instance) = instance.reopen();
    let url = instance.url.as_str();
    assert_eq!(
        post(url, 2, second, &b, instance.owner.as_str())?.status(),
        500
    );
    assert_eq!(current(url, &instance.owner)?, a_receipt);
    stop_server(server);
    assert_eq!(snapshot(&db, &id)?, (2, 1, 2, 1, 1));
    Connection::open(&db)?.execute_batch("DROP TRIGGER reject_publication")?;

    let (server, instance) = instance.reopen();
    let url = instance.url.as_str();
    let b_receipt = post(url, 2, second, &b, instance.owner.as_str())?
        .error_for_status()?
        .json::<Value>()?;
    assert_eq!(b_receipt["issue_version"], 3);
    assert_eq!(
        post(url, 2, second, &a, instance.owner.as_str())?.status(),
        409
    );
    let reordered = json!({"files":[a["files"][1],a["files"][0]]});
    assert_eq!(
        post(url, 1, first, &reordered, instance.owner.as_str())?
            .error_for_status()?
            .json::<Value>()?,
        a_receipt
    );
    assert_eq!(current(url, &instance.owner)?, b_receipt);
    stop_server(server);
    assert_eq!(snapshot(&db, &id)?, (3, 2, 3, 2, 2));

    let bundle = root.join("bundle");
    let restored = root.join("restored");
    let schema = |path: &Path| -> rusqlite::Result<u32> {
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?
            .pragma_query_value(None, "user_version", |row| row.get(0))
    };
    let report = success(&mut instance.backup(&bundle));
    assert_eq!(report["instances"]["work"]["schema"], schema(&db)?);
    assert_eq!(success(maintenance("verify").arg(&bundle)), report);
    let restored_report = success(maintenance("restore").arg(&bundle).arg(&restored));
    let restored_details = &restored_report["instances"]["work"];
    assert_eq!(
        restored_details["schema"],
        report["instances"]["work"]["schema"]
    );
    assert_eq!(
        restored_details["schema"],
        schema(&restored.join("instances").join(db.file_name().unwrap()))?
    );
    assert!(restored_details["restore"]["restore_id"].is_string());
    let (server, restored_instance) = NamedInstance::open(restored, "work", instance.owner.clone());
    let url = restored_instance.url.as_str();
    assert_eq!(current(url, &instance.owner)?, b_receipt);
    assert_eq!(
        a_member(url, instance.owner.as_str())?
            .error_for_status()?
            .bytes()?
            .as_ref(),
        html
    );
    let b_id = b_receipt["version_id"].as_str().unwrap();
    assert_eq!(
        web.get(format!("{url}{route}/{b_id}/member"))
            .query(&[("path", "out/page.html")])
            .bearer_auth(instance.owner.as_str())
            .send()?
            .error_for_status()?
            .bytes()?
            .as_ref(),
        b"revised version"
    );
    assert_eq!(
        post(url, 1, first, &a, instance.owner.as_str())?
            .error_for_status()?
            .json::<Value>()?,
        a_receipt
    );
    stop_server(server);

    // Make an internally inconsistent copy and recalculate its outer checksum.
    let bundled_db = bundle.join("instances").join(db.file_name().unwrap());
    let damaged = Connection::open(&bundled_db)?;
    damaged.execute(
        "DELETE FROM artifact_folder_members WHERE folder=? AND path='data/copy'",
        [a_id],
    )?;
    drop(damaged);
    let manifest_path = bundle.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    let bytes = fs::read(&bundled_db)?;
    let file_id = bundled_db.file_stem().unwrap().to_str().unwrap();
    manifest["instances"][file_id]["bytes"] = json!(bytes.len());
    manifest["instances"][file_id]["sha256"] = json!(hex::encode(digest(&SHA256, &bytes)));
    fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
    let discarded = root.join("discarded");
    fs::copy(&bundled_db, &db)?;
    for result in [
        instance.backup(&discarded).output()?,
        maintenance("verify").arg(&bundle).output()?,
        maintenance("restore")
            .arg(&bundle)
            .arg(&discarded)
            .output()?,
    ] {
        assert!(!result.status.success());
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            error.contains("folder manifest SHA-256 mismatch"),
            "{error}"
        );
    }
    assert!(!discarded.exists());
    Ok(())
}

#[test]
fn file_and_folder_publishers_share_the_issue_version() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let db = instance.database();
    let url = instance.url.as_str();
    let id = issue(&instance, "concurrent publications");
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
                .post(format!("{url}/v1/projects/default/issues/{id}/artifacts"))
                .query(&query)
                .bearer_auth(instance.owner.as_str())
                .body("file")
                .send()?
                .status()
                .as_u16())
        });
        let query = json!({"name":"proof","base_version":1,"request_id":Uuid::new_v4()});
        barrier.wait();
        let folder = web
            .post(format!("{url}/v1/projects/default/issues/{id}/folders"))
            .query(&query)
            .bearer_auth(instance.owner.as_str())
            .json(&json!({"files":[file("proof", b"folder")]}))
            .send()?
            .status()
            .as_u16();
        Ok([single.join().unwrap()?, folder])
    })?;
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409]);
    stop_server(server);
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

#[test]
fn artifact_history_numbers_ignore_an_issue_edit_and_other_names() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let id = issue(&instance, "one name, multiple kinds");
    let owner = || artifact_cli(&instance, &instance.owner);
    let run = |args: &[&str]| -> Result<Value> {
        let output = owner().args(args).output()?;
        assert!(output.status.success(), "{output:?}");
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let dir = root.path().join("input");
    fs::create_dir(&dir)?;
    let attach_folder = |base: &str| {
        run(&[
            "artifact",
            "attach",
            &id,
            "proof",
            "--folder",
            dir.to_str().unwrap(),
            "--base-version",
            base,
        ])
    };
    fs::write(dir.join("report"), b"first folder")?;
    let first = attach_folder("1")?;
    assert_eq!(first["version"], 1);
    let edited = owner()
        .args([
            "issue",
            "edit",
            &id,
            "--task",
            "renamed",
            "--base-version",
            "2",
        ])
        .output()?;
    assert!(edited.status.success(), "{edited:?}");

    let blob = root.path().join("blob");
    fs::write(&blob, b"ordinary file")?;
    let attach_file = |name: &str, base: &str| {
        run(&[
            "artifact",
            "attach",
            &id,
            name,
            "--file",
            blob.to_str().unwrap(),
            "--base-version",
            base,
        ])
    };
    assert_eq!(attach_file("independent", "3")?["version"], 1);
    fs::write(dir.join("report"), b"second folder")?;
    let second = attach_folder("4")?;
    assert_eq!(second["version"], 2);
    assert_eq!(second["issue_version"], 5);
    let third = attach_file("proof", "5")?;
    assert_eq!(third["version"], 3);

    let page = run(&["artifact", "show", &id, "proof", "--json"])?;
    assert_eq!(page["current"]["version_id"], third["version_id"]);
    assert_eq!(page["history"][0]["version_id"], second["version_id"]);
    assert_eq!(page["history"][1]["version_id"], first["version_id"]);
    for (ordinal, expected) in [
        ("1", b"first folder".as_slice()),
        ("2", b"second folder".as_slice()),
    ] {
        let out = root.path().join(format!("v{ordinal}"));
        accepted_download(&instance, &id, ordinal, &out)?;
        assert_eq!(fs::read(out.join("report"))?, expected);
    }
    for (out, flags) in [("v3", &["--version", "3"][..]), ("latest", &[][..])] {
        let path = root.path().join(out);
        let output = owner()
            .args(["artifact", "get", &id, "proof", "--out"])
            .arg(&path)
            .args(flags)
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(fs::read(path)?, b"ordinary file");
    }
    Ok(())
}

#[test]
fn upload_request_id_cannot_change_between_blob_and_folder() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let db = instance.database();
    let url = instance.url.as_str();
    let id = issue(&instance, "request id fence");
    let web = reqwest::blocking::Client::new();
    let post = |directory, base: i64, request: Uuid, key: &str| -> Result<_> {
        let meta = json!({"name":"proof", "base_version":base, "request_id":request});
        Ok(if directory {
            web.post(format!("{url}/v1/projects/default/issues/{id}/folders"))
                .query(&meta)
                .json(&json!({"files":[file("member", b"folder evidence")]}))
        } else {
            let mut meta = meta;
            meta["sha256"] = json!(hex::encode(digest(&SHA256, b"blob evidence")));
            web.post(format!("{url}/v1/projects/default/issues/{id}/artifacts"))
                .query(&meta)
                .body("blob evidence")
        }
        .bearer_auth(key)
        .send()?)
    };
    let file_request = Uuid::new_v4();
    let folder_request = Uuid::new_v4();
    let file: Value = post(false, 1, file_request, instance.owner.as_str())?
        .error_for_status()?
        .json()?;
    assert_eq!(file["version"], 1);
    let denied = post(true, 2, file_request, RUNNER)?;
    assert_eq!(denied.status(), 403);
    let invalid = post(true, 2, file_request, instance.owner.as_str())?;
    assert_eq!(invalid.status(), 409);
    let conflict = invalid.text()?;
    assert_eq!(conflict, "request ID already used for an artifact upload");
    let folder: Value = post(true, 2, folder_request, instance.owner.as_str())?
        .error_for_status()?
        .json()?;
    assert_eq!(folder["version"], 2);
    let denied = post(false, 3, folder_request, RUNNER)?;
    assert_eq!(denied.status(), 403);
    let invalid = post(false, 3, folder_request, instance.owner.as_str())?;
    assert_eq!(invalid.status(), 409);
    assert_eq!(invalid.text()?, conflict);
    assert_eq!(
        post(false, 1, file_request, instance.owner.as_str())?
            .error_for_status()?
            .json::<Value>()?,
        file
    );
    assert_eq!(
        post(true, 2, folder_request, instance.owner.as_str())?
            .error_for_status()?
            .json::<Value>()?,
        folder
    );
    let latest: Value = post(false, 3, Uuid::new_v4(), instance.owner.as_str())?
        .error_for_status()?
        .json()?;
    assert_eq!(latest["version"], 3);
    stop_server(server);
    assert_eq!(snapshot(&db, &id)?, (4, 1, 1, 2, 3));
    Ok(())
}
