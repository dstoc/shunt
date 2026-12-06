use std::ffi::OsString;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::ffi::OsStringExt;
use std::process::{Command, Output};
use std::time::Duration;

use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::{Json, Router};
use serde_json::{Value, json};

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_shunt"));
    command.env_clear();
    command
}

fn report(command: &mut Command) -> Value {
    parse_report(command.output().unwrap())
}

fn parse_report(output: Output) -> Value {
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn config_reports_default_and_canonical_environment_origins() {
    let default = report(cli().args(["config", "--json"]));
    assert_eq!(
        default["server"],
        json!({"origin":"http://127.0.0.1:3000","source":"default"})
    );
    for (setting, expected) in [
        ("http://127.0.0.2:8180/", "http://127.0.0.2:8180"),
        ("HTTP://[::1]:8181/", "http://[::1]:8181"),
    ] {
        let from_environment = report(
            cli()
                .env("SHUNT_SERVER", setting)
                .args(["config", "--json"]),
        );
        assert_eq!(
            from_environment["server"],
            json!({"origin":expected,"source":"SHUNT_SERVER"})
        );
    }
}

#[test]
fn removed_server_flag_is_rejected_before_or_after_the_command() {
    for args in [
        ["--server", "http://127.0.0.1:8181", "config", "--json"],
        ["config", "--json", "--server", "http://127.0.0.1:8181"],
    ] {
        let output = cli().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument '--server'"));
    }
}

async fn bounded_output(command: Command) -> Output {
    tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::from(command)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("CLI fixture exceeded its deadline")
    .unwrap()
}

#[tokio::test]
async fn config_and_api_commands_use_the_same_canonical_origin() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let origin = format!("http://{address}");
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(|method: Method, uri: Uri| async move {
            Json(json!({"method": method.as_str(), "target": uri.to_string()}))
        });
        axum::serve(listener, app).await.unwrap();
    });

    for endpoint in [
        &origin,
        &format!("{origin}/"),
        &format!("HTTP://{address}/ "),
    ] {
        let mut config = cli();
        config
            .env("SHUNT_SERVER", endpoint)
            .args(["config", "--json"]);
        let config = parse_report(bounded_output(config).await);
        assert_eq!(config["server"]["origin"], origin);

        let mut status = cli();
        status
            .env("SHUNT_API_KEY", "sk-shu-fixture-only")
            .env("SHUNT_SERVER", endpoint)
            .args(["restore", "status"]);
        assert_eq!(
            parse_report(bounded_output(status).await),
            json!({"method": "GET", "target": "/v1/restore"}),
            "endpoint argument {endpoint:?}"
        );
    }
    server.abort();
}

#[tokio::test]
async fn project_names_resolve_to_ids_before_owner_collection_or_issue_requests() {
    const NAME: &str = "Ops / Night Shift";
    const ISSUE: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    const FOREIGN: &str = "5dfad185-68e4-4a37-9ded-f2996f309839";
    const METADATA: &str = "/v1/projects";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (observed, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let observed = observed.clone();
            async move {
                observed.send((method.clone(), uri.to_string())).unwrap();
                match uri.path() {
                    METADATA
                        if headers
                            .get("authorization")
                            .is_some_and(|value| value == "Bearer sk-shu-denied") =>
                    {
                        (StatusCode::FORBIDDEN, Json(json!({})))
                    }
                    METADATA if headers.get("authorization").is_some_and(|value| value == "Bearer sk-shu-empty") => (
                        StatusCode::OK,
                        Json(json!({"items":[],"next_after":null})),
                    ),
                    METADATA if headers.get("authorization").is_some_and(|value| value == "Bearer sk-shu-many") => (
                        StatusCode::OK,
                        Json(json!({"items":[{"id":"default","name":"default","default_workflow_id":ISSUE},
                            {"id":"ops-7","name":NAME,"default_workflow_id":ISSUE}],"next_after":null})),
                    ),
                    METADATA if headers.get("authorization").is_some_and(|value| value == "Bearer sk-shu-more") => (
                        StatusCode::OK,
                        Json(json!({"items":[{"id":"ops-7","name":NAME,"default_workflow_id":ISSUE}],"next_after":"ops-7"})),
                    ),
                    METADATA if uri.query() == Some("selector=ops-7") => (
                        StatusCode::OK,
                        Json(json!({"items":[{"id":"ambiguous","name":"ops-7","default_workflow_id":ISSUE},
                            {"id":"ops-7","name":NAME,"default_workflow_id":ISSUE}],"next_after":null})),
                    ),
                    METADATA if uri.query() == Some("selector=default") => (
                        StatusCode::OK,
                        Json(json!({"items":[{"id":"default","name":"default","default_workflow_id":ISSUE}],"next_after":null})),
                    ),
                    METADATA => (
                        StatusCode::OK,
                        Json(json!({"items":[{"id":"ops-7","name":NAME,"default_workflow_id":ISSUE}],"next_after":null})),
                    ),
                    "/v1/projects/ops-7/issues" if uri.query() == Some("number=42") => (
                        StatusCode::OK,
                        Json(json!({"items":[{"number":42,"issue_id":ISSUE}],"next_cursor":null})),
                    ),
                    path if path == format!("/v1/projects/ops-7/issues/{ISSUE}/folders") => (
                        StatusCode::OK,
                        Json(json!({"version_id":FOREIGN,"issue_version":2,"kind":"file","content_type":null})),
                    ),
                    path if path == format!("/v1/projects/ops-7/issues/{ISSUE}/folders/{FOREIGN}") => (
                        StatusCode::OK,
                        Json(json!([{"path":"one.txt","bytes":1,"sha256":"0".repeat(64)}])),
                    ),
                    path if path == format!("/v1/projects/ops-7/issues/{ISSUE}/folders/{FOREIGN}/member") => (
                        StatusCode::NOT_FOUND, Json(json!({})),
                    ),
                    path if path == format!("/v1/projects/ops-7/issues/{ISSUE}")
                        && method == Method::PATCH => (StatusCode::NO_CONTENT, Json(json!(null))),
                    path if path == format!("/v1/projects/ops-7/issues/{FOREIGN}") => (
                        StatusCode::NOT_FOUND, Json(json!({})),
                    ),
                    _ => (StatusCode::OK, Json(json!({"items":[],"next_cursor":null}))),
                }
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let owner = || {
        let mut command = cli();
        command
            .env("SHUNT_API_KEY", "sk-shu-fixture-only")
            .env("SHUNT_SERVER", &origin);
        command
    };
    let mut expect = |expected: &[(Method, &str)]| {
        for (method, target) in expected {
            assert_eq!(
                requests.try_recv().unwrap(),
                (method.clone(), (*target).into())
            );
        }
        assert!(requests.try_recv().is_err());
    };
    let catalog = |selector| {
        let url = reqwest::Url::parse_with_params(
            "http://127.0.0.1/v1/projects",
            [("selector", selector)],
        )
        .unwrap();
        format!("{METADATA}?{}", url.query().unwrap())
    };
    for (explicit, environment, selected) in [
        (None, None, None),
        (None, Some(NAME), Some(NAME)),
        (Some("ops-7"), Some("default"), Some("ops-7")),
        (Some(NAME), Some("missing"), Some(NAME)),
    ] {
        for (operation, method) in [
            (&["issue", "list", "--json"][..], Method::GET),
            (&["issue", "create", "--task", "fixture"][..], Method::POST),
        ] {
            let mut request = owner();
            if let Some(selector) = explicit {
                request.args(["--project", selector]);
            }
            if let Some(value) = environment {
                request.env("SHUNT_PROJECT", value);
            }
            request.args(operation);
            assert_eq!(
                parse_report(bounded_output(request).await),
                json!({"items":[],"next_cursor":null})
            );
            let lookup = selected.map_or_else(|| METADATA.into(), catalog);
            expect(&[
                (Method::GET, &lookup),
                (method, "/v1/projects/ops-7/issues"),
            ]);
        }
    }

    let reference = format!("{NAME}/42");
    let mut show = owner();
    show.env("SHUNT_PROJECT", "default")
        .args(["issue", "show", &reference]);
    parse_report(bounded_output(show).await);
    expect(&[
        (Method::GET, &catalog(NAME)),
        (Method::GET, "/v1/projects/ops-7/issues?number=42"),
        (Method::GET, &format!("/v1/projects/ops-7/issues/{ISSUE}")),
    ]);

    for (setting, lookup) in [(None, METADATA.to_owned()), (Some(NAME), catalog(NAME))] {
        let mut show = owner();
        if let Some(setting) = setting {
            show.env("SHUNT_PROJECT", setting);
        }
        show.args(["issue", "show", "42"]);
        parse_report(bounded_output(show).await);
        expect(&[
            (Method::GET, &lookup),
            (Method::GET, "/v1/projects/ops-7/issues?number=42"),
            (Method::GET, &format!("/v1/projects/ops-7/issues/{ISSUE}")),
        ]);
    }

    let mut invalid = owner();
    invalid
        .env("SHUNT_PROJECT", "")
        .args(["issue", "show", "42"]);
    let output = bounded_output(invalid).await;
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("SHUNT_PROJECT must be a nonempty"));
    expect(&[]);

    let mut show = owner();
    show.env("SHUNT_PROJECT", "missing")
        .args(["issue", "show", ISSUE]);
    parse_report(bounded_output(show).await);
    expect(&[(Method::GET, &format!("/v1/issues/{ISSUE}"))]);
    for (ambient, issue) in [("default", reference.as_str()), (NAME, "42")] {
        let mut actions = owner();
        actions
            .env("SHUNT_PROJECT", ambient)
            .args(["issue", "actions", issue]);
        parse_report(bounded_output(actions).await);
        expect(&[
            (Method::GET, &catalog(NAME)),
            (Method::GET, "/v1/projects/ops-7/issues?number=42"),
            (
                Method::GET,
                &format!("/v1/projects/ops-7/issues/{ISSUE}/workflow"),
            ),
        ]);
    }
    let mut actions = owner();
    actions
        .env("SHUNT_PROJECT", "missing")
        .args(["issue", "actions", ISSUE]);
    parse_report(bounded_output(actions).await);
    expect(&[(Method::GET, &format!("/v1/issues/{ISSUE}/workflow"))]);

    for (verb, suffix) in [("show", ""), ("usage", "/usage")] {
        for (ambient, issue) in [("default", reference.as_str()), (NAME, "42")] {
            let mut detail = owner();
            detail
                .env("SHUNT_PROJECT", ambient)
                .args(["issue", verb, issue, "--run", FOREIGN]);
            parse_report(bounded_output(detail).await);
            expect(&[
                (Method::GET, &catalog(NAME)),
                (Method::GET, "/v1/projects/ops-7/issues?number=42"),
                (
                    Method::GET,
                    &format!("/v1/projects/ops-7/issues/{ISSUE}/runs/{FOREIGN}{suffix}"),
                ),
            ]);
        }
        let mut detail = owner();
        detail
            .env("SHUNT_PROJECT", "missing")
            .args(["issue", verb, ISSUE, "--run", FOREIGN]);
        parse_report(bounded_output(detail).await);
        expect(&[(
            Method::GET,
            &format!("/v1/issues/{ISSUE}/runs/{FOREIGN}{suffix}"),
        )]);
    }

    for (key, problem) in [
        ("sk-shu-empty", "no accessible projects"),
        ("sk-shu-many", "multiple accessible projects"),
        ("sk-shu-more", "multiple accessible projects"),
    ] {
        let mut show = owner();
        show.env("SHUNT_API_KEY", key).args(["issue", "show", "42"]);
        let output = bounded_output(show).await;
        assert!(!output.status.success() && output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(problem));
        expect(&[(Method::GET, METADATA)]);
    }

    for (args, path) in [
        (&["project", "show"][..], "/v1/projects/ops-7/pickup"),
        (&["context", "list"], "/v1/projects/ops-7/context/items"),
        (
            &["usage", "export", "--since", "1", "--until", "2"],
            "/v1/projects/ops-7/runs/usage?since=1&until=2",
        ),
    ] {
        let mut command = owner();
        command.env("SHUNT_PROJECT", NAME).args(args);
        parse_report(bounded_output(command).await);
        expect(&[(Method::GET, &catalog(NAME)), (Method::GET, path)]);
    }

    for (args, method) in [
        (&["issue", "comments", "42"][..], Method::GET),
        (
            &["issue", "comment", "42", "--blind", "--body", "note"],
            Method::POST,
        ),
    ] {
        let mut comment = owner();
        comment.env("SHUNT_PROJECT", NAME).args(args);
        parse_report(bounded_output(comment).await);
        expect(&[
            (Method::GET, &catalog(NAME)),
            (Method::GET, "/v1/projects/ops-7/issues?number=42"),
            (
                method,
                &format!("/v1/projects/ops-7/issues/{ISSUE}/comments"),
            ),
        ]);
    }
    let mut legacy = owner();
    legacy
        .env("SHUNT_API_KEY", "sk-shu-many")
        .args(["issue", "comments", "42"]);
    let output = bounded_output(legacy).await;
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("multiple accessible projects"));
    expect(&[(Method::GET, METADATA)]);

    let mut agent = owner();
    agent
        .env("SHUNT_PROJECT", "missing")
        .env("SHUNT_API_KEY", "sk-shr-synthetic-project-fixture")
        .env("SHUNT_AGENT_RUN", ISSUE)
        .env("SHUNT_AGENT_EXECUTION", FOREIGN)
        .args(["issue", "list", "--json"]);
    parse_report(bounded_output(agent).await);
    expect(&[(
        Method::GET,
        &format!("/v1/issues?run_id={ISSUE}&execution_id={FOREIGN}"),
    )]);

    for (ambient, issue) in [("default", reference.as_str()), (NAME, "42")] {
        let mut revoke = owner();
        revoke
            .env("SHUNT_PROJECT", ambient)
            .args(["issue", "revoke", issue, "--claim", FOREIGN]);
        assert!(bounded_output(revoke).await.status.success());
        expect(&[
            (Method::GET, &catalog(NAME)),
            (Method::GET, "/v1/projects/ops-7/issues?number=42"),
            (
                Method::POST,
                &format!("/v1/projects/ops-7/issues/{ISSUE}/claims/{FOREIGN}/revoke"),
            ),
        ]);
    }
    let mut revoke = owner();
    revoke
        .env("SHUNT_PROJECT", "missing")
        .args(["issue", "revoke", ISSUE, "--claim", FOREIGN]);
    assert!(bounded_output(revoke).await.status.success());
    expect(&[(
        Method::POST,
        &format!("/v1/issues/{ISSUE}/claims/{FOREIGN}/revoke"),
    )]);

    let mut folder_current = owner();
    folder_current
        .env("SHUNT_PROJECT", NAME)
        .args(["artifact", "folder", "current", "42", "proof"]);
    assert!(bounded_output(folder_current).await.status.success());
    let folders = format!("/v1/projects/ops-7/issues/{ISSUE}/folders");
    expect(&[
        (Method::GET, &catalog(NAME)),
        (Method::GET, "/v1/projects/ops-7/issues?number=42"),
        (Method::GET, &format!("{folders}?name=proof")),
    ]);

    let version = format!("{folders}/{FOREIGN}");
    let mut folder_show = owner();
    folder_show
        .env("SHUNT_PROJECT", "default")
        .args(["artifact", "folder", "show", &reference, FOREIGN, "--json"]);
    assert!(bounded_output(folder_show).await.status.success());
    expect(&[
        (Method::GET, &catalog(NAME)),
        (Method::GET, "/v1/projects/ops-7/issues?number=42"),
        (Method::GET, &version),
    ]);

    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("one.txt"), "fixture").unwrap();
    let mut folder_upload = owner();
    folder_upload
        .env("SHUNT_PROJECT", NAME)
        .args(["artifact", "folder", "upload", "42", "proof"])
        .arg(&source)
        .args(["--base-version", "1", "--request-id", FOREIGN]);
    let output = bounded_output(folder_upload).await;
    assert!(output.status.success(), "{output:?}");
    expect(&[
        (Method::GET, &catalog(NAME)),
        (Method::GET, "/v1/projects/ops-7/issues?number=42"),
        (
            Method::POST,
            &format!("{folders}?name=proof&request_id={FOREIGN}&base_version=1"),
        ),
    ]);

    let out = root.path().join("proof");
    let mut folder_download = owner();
    folder_download
        .env("SHUNT_PROJECT", NAME)
        .args(["artifact", "folder", "download", "42", FOREIGN, "--out"])
        .arg(&out);
    let output = bounded_output(folder_download).await;
    assert!(!output.status.success() && !out.exists(), "{output:?}");
    expect(&[
        (Method::GET, &catalog(NAME)),
        (Method::GET, "/v1/projects/ops-7/issues?number=42"),
        (Method::GET, &version),
        (Method::GET, &format!("{version}/member?path=one.txt")),
    ]);

    let qualified_duplicate = format!("/v1/projects/ops-7/issues/{ISSUE}/duplicate");
    let mut duplicate = owner();
    duplicate.env("SHUNT_PROJECT", "default").args([
        "issue",
        "duplicate",
        "add",
        FOREIGN,
        &reference,
    ]);
    assert!(bounded_output(duplicate).await.status.success());
    expect(&[
        (Method::GET, &catalog(NAME)),
        (Method::GET, "/v1/projects/ops-7/issues?number=42"),
        (
            Method::POST,
            &format!("/v1/projects/ops-7/issues/{FOREIGN}/duplicate"),
        ),
    ]);

    let mut duplicate = owner();
    duplicate
        .env("SHUNT_PROJECT", NAME)
        .args(["issue", "duplicate", "move", "42", FOREIGN, ISSUE]);
    assert!(bounded_output(duplicate).await.status.success());
    expect(&[
        (Method::GET, &catalog(NAME)),
        (Method::GET, "/v1/projects/ops-7/issues?number=42"),
        (Method::POST, &qualified_duplicate),
    ]);

    let mut duplicate = owner();
    duplicate.env("SHUNT_PROJECT", "missing").args([
        "issue",
        "duplicate",
        "remove",
        ISSUE,
        FOREIGN,
    ]);
    assert!(bounded_output(duplicate).await.status.success());
    expect(&[(Method::POST, &format!("/v1/issues/{ISSUE}/duplicate"))]);

    let mut edit = owner();
    edit.args([
        "issue",
        "edit",
        &reference,
        "--task",
        "edited",
        "--base-version",
        "1",
    ]);
    assert!(bounded_output(edit).await.status.success());
    expect(&[
        (Method::GET, &catalog(NAME)),
        (Method::GET, "/v1/projects/ops-7/issues?number=42"),
        (Method::PATCH, &format!("/v1/projects/ops-7/issues/{ISSUE}")),
    ]);

    for flag in ["--blocked-by", "--blocks", "--duplicate-of"] {
        let mut create = owner();
        create.args([
            "--project",
            NAME,
            "issue",
            "create",
            "--task",
            "fixture",
            flag,
            "default/42",
        ]);
        let result = bounded_output(create).await;
        assert!(!result.status.success() && result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("different project"));
        expect(&[
            (Method::GET, &catalog(NAME)),
            (Method::GET, &catalog("default")),
        ]);
    }

    let mut create = owner();
    create.args([
        "--project",
        NAME,
        "issue",
        "create",
        "--task",
        "fixture",
        "--blocked-by",
        FOREIGN,
    ]);
    let result = bounded_output(create).await;
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("HTTP 404"));
    expect(&[
        (Method::GET, &catalog(NAME)),
        (Method::GET, &format!("/v1/projects/ops-7/issues/{FOREIGN}")),
    ]);

    for selector in ["ops / Night Shift", "Ops/Night Shift", "missing"] {
        let mut list = owner();
        list.args(["--project", selector, "issue", "list", "--json"]);
        let output = bounded_output(list).await;
        assert!(!output.status.success() && output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("unknown project"));
        expect(&[(Method::GET, &catalog(selector))]);
    }

    let mut invalid = owner();
    invalid.args(["issue", "show", "Ops / Night Shift/no"]);
    assert_eq!(bounded_output(invalid).await.status.code(), Some(2));
    expect(&[]);

    let mut denied = owner();
    denied
        .env("SHUNT_API_KEY", "sk-shu-denied")
        .args(["issue", "show", &reference]);
    let output = bounded_output(denied).await;
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 403"));
    expect(&[(Method::GET, &catalog(NAME))]);

    let mut list_projects = owner();
    list_projects
        .env("SHUNT_PROJECT", "missing")
        .args(["project", "list", "--after", "default"]);
    assert!(parse_report(bounded_output(list_projects).await)["items"].is_array());
    expect(&[(Method::GET, "/v1/projects?after=default")]);

    let mut create_project = owner();
    create_project.env("SHUNT_PROJECT", "missing").args([
        "project",
        "create",
        "ops-7",
        "--name",
        NAME,
        "--workflow-id",
        ISSUE,
        "--workflow-revision",
        "1",
    ]);
    parse_report(bounded_output(create_project).await);
    expect(&[(Method::POST, "/v1/projects")]);

    let mut unsupported = owner();
    unsupported.args([
        "--project",
        NAME,
        "issue",
        "edit",
        "1",
        "--task",
        "fixture",
        "--base-version",
        "1",
    ]);
    let output = bounded_output(unsupported).await;
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--project is supported only"));
    expect(&[]);
    server.abort();
}

#[tokio::test]
async fn config_reports_key_presence_without_contacting_the_api() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    for (value, kind) in [
        (None, None),
        (
            Some(OsString::from("sk-shu-synthetic-owner-marker")),
            Some("owner"),
        ),
        (
            Some(OsString::from("sk-shn-synthetic-runner-marker")),
            Some("runner"),
        ),
        (
            Some(OsString::from("sk-she-synthetic-external-marker")),
            Some("integration"),
        ),
        (
            Some(OsString::from("sk-shr-synthetic-run-marker")),
            Some("run"),
        ),
        (
            Some(OsString::from_vec(b"synthetic-key-marker-\xff".to_vec())),
            None,
        ),
    ] {
        let mut command = cli();
        if let Some(ref value) = value {
            command.env("SHUNT_API_KEY", value);
        }
        command
            .env("SHUNT_SERVER_SEED", "synthetic-seed-marker")
            .env("SHUNT_SERVER", &endpoint)
            .env("SHUNT_PROJECT", "")
            .args(["config", "--json"]);
        let output = bounded_output(command).await;
        assert_no_marker(&output);
        assert_eq!(
            parse_report(output),
            json!({
                "server":{"origin":endpoint,"source":"SHUNT_SERVER"},
                "key":{"name":"SHUNT_API_KEY","present":value.is_some(),
                       "source":value.is_some().then_some("environment"),"kind":kind}
            })
        );
    }
    let mut command = cli();
    command
        .env("SHUNT_API_KEY", "sk-shn-synthetic-runner-marker")
        .env("SHUNT_SERVER", &endpoint)
        .arg("config");
    let output = bounded_output(command).await;
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("API origin {endpoint} (SHUNT_SERVER)\nSHUNT_API_KEY set (environment)\n")
    );
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn assert_no_marker(output: &Output) {
    for bytes in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains("synthetic-"));
    }
}

#[test]
fn invalid_origins_fail_without_echoing_inputs() {
    for origin in [
        "",
        "synthetic-invalid-origin",
        "http://synthetic-user:synthetic-password@127.0.0.1:8180",
        "http://127.0.0.1:8180/?key=synthetic-query",
        "http://127.0.0.1:8180/synthetic-path",
        "http://127.0.0.1:8180/#synthetic-fragment",
        "https://synthetic-host.invalid",
    ]
    .map(OsString::from)
    .into_iter()
    .chain([OsString::from_vec(b"synthetic-invalid-utf8-\xff".to_vec())])
    {
        for args in [
            &["config"][..],
            &["config", "--json"],
            &["restore", "status"],
        ] {
            let output = cli()
                .env("SHUNT_SERVER", &origin)
                .args(args)
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            if args[0] == "config" {
                assert!(
                    String::from_utf8_lossy(&output.stderr)
                        .contains("invalid API origin from SHUNT_SERVER")
                );
            }
            assert_no_marker(&output);
        }
    }
}

#[test]
fn help_names_the_server_setting_without_displaying_its_value() {
    let origin = "http://synthetic-user:synthetic-password@127.0.0.1/?key=synthetic-query";
    for (args, expected) in [
        (&["--help"][..], "Show the effective API origin"),
        (&["config", "--help"][..], "--json"),
    ] {
        let output = cli()
            .env("SHUNT_SERVER", origin)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        let help = String::from_utf8_lossy(&output.stdout);
        assert!(help.contains("SHUNT_SERVER"));
        assert!(!help.contains("--server"));
        assert!(help.contains(expected));
        if args == ["--help"] {
            for label in [
                "client commands",
                "SHUNT_PROJECT",
                "runner and execute",
                "serve --listen",
                "Backups work offline",
            ] {
                assert!(help.contains(label), "{help}");
            }
        }
        assert_no_marker(&output);
    }
}

#[test]
fn create_help_respects_credential_modes_and_retires_old_verbs() {
    for (key, visible, hidden) in [
        (
            "sk-shr-synthetic-run",
            [
                "--parent",
                "--base-version",
                "--requested-state",
                "--blocks-parent",
            ],
            [
                "--workflow-revision",
                "--blocked-by",
                "--blocks <",
                "--duplicate-of",
            ],
        ),
        (
            "sk-shu-synthetic-owner",
            [
                "--workflow-revision",
                "--blocked-by",
                "--blocks ",
                "--duplicate-of",
            ],
            [
                "--parent",
                "--base-version",
                "--requested-state",
                "--blocks-parent",
            ],
        ),
    ] {
        let output = cli()
            .env("SHUNT_API_KEY", key)
            .args(["issue", "create", "--help"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(visible.iter().all(|flag| help.contains(flag)), "{help}");
        assert!(!hidden.iter().any(|flag| help.contains(flag)), "{help}");
    }
    for (group, verbs) in [
        ("run", &["inspect", "take", "propose"][..]),
        ("workflow", &["inspect", "take"][..]),
        ("agent", &["queue", "claim", "inspect", "take"][..]),
        ("issue", &["workflow"][..]),
    ] {
        for verb in verbs {
            let output = cli().args([group, verb, "--help"]).output().unwrap();
            assert_eq!(output.status.code(), Some(2), "{output:?}");
        }
    }
}

#[test]
fn issue_help_lists_short_summaries_and_keeps_details_in_subcommands() {
    let output = cli().args(["issue", "--help"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let listing = String::from_utf8(output.stdout).unwrap();
    for (verb, summary, details) in [
        (
            "show",
            "Show an issue.",
            ["--run", "including its ordered log chunks"],
        ),
        (
            "actions",
            "Show available workflow actions.",
            ["issue activate", "--evidence-version once per gate"],
        ),
    ] {
        assert!(
            listing.lines().any(|line| {
                line.trim_start()
                    .split_once(char::is_whitespace)
                    .is_some_and(|(name, description)| {
                        name == verb && description.trim() == summary
                    })
            }),
            "{listing}"
        );
        let mut command = cli();
        if verb == "actions" {
            command.env("SHUNT_API_KEY", "sk-shu-synthetic-owner");
        }
        let output = command.args(["issue", verb, "--help"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        assert_eq!(help.lines().next(), Some(summary));
        for detail in details {
            assert!(help.contains(detail), "{help}");
        }
    }
}

#[test]
fn issue_json_sections_are_long_help_only_for_owner_and_run_keys() {
    let render = |key: &str, verb: &str, flag: &str| {
        let output = cli()
            .env("SHUNT_API_KEY", key)
            .args(["issue", verb, flag])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    for key in ["sk-shu-synthetic-owner", "sk-shr-synthetic-run"] {
        let long = render(key, "list", "--help");
        assert!(long.contains("JSON Output (--json)"), "{long}");
        assert!(long.contains("The default output is a table."), "{long}");
        assert!(long.contains("next_cursor: string | null"), "{long}");
        assert!(long.contains("workflow_state: string | null"), "{long}");
        assert_eq!(
            long.contains("--claimed"),
            key.starts_with("sk-shr-"),
            "{long}"
        );
        assert!(!render(key, "list", "-h").contains("JSON Output"));
    }
    let key = "sk-shr-synthetic-run";
    for (key, sees_queue) in [(key, true), ("sk-shu-synthetic-owner", false)] {
        let output = cli()
            .env("SHUNT_API_KEY", key)
            .args(["issue", "--help"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            help.lines()
                .any(|line| line.trim_start().starts_with("queue ")),
            sees_queue
        );
    }
    assert!(render(key, "queue", "--help").contains("type IssueQueue = Array<Candidate>;"));
    let short = render(key, "queue", "-h");
    assert!(!short.contains("JSON Output"));
    assert!(short.contains("--help"));
    assert!(!short.contains("--server"));
    let long = render(key, "claim", "--help");
    assert!(long.contains("JSON Input (--candidate)"), "{long}");
    assert!(long.contains("Pass one item from issue queue unchanged."));
    assert!(long.contains("type ClaimId = string;"), "{long}");
    let short = render(key, "claim", "-h");
    assert!(short.contains("--candidate <CANDIDATE>"), "{short}");
    assert!(!short.contains("JSON Input"), "{short}");
    assert!(!short.contains("JSON Output"), "{short}");
}

fn assert_workflow_declarations(page: &str, root: &str, extra: &[&str]) {
    let mut names: Vec<_> = page
        .lines()
        .filter_map(|line| line.strip_prefix("type "))
        .map(|line| line.split_once(" = ").unwrap().0)
        .collect();
    let mut expected = vec![
        root,
        "ArtifactKind",
        "ArtifactRequirement",
        "GateCheck",
        "HandoffBlocker",
        "StateEntry",
        "WorkflowStateId",
    ];
    expected.extend_from_slice(extra);
    names.sort_unstable();
    expected.sort_unstable();
    assert_eq!(names, expected, "{page}");
}

#[test]
fn issue_output_help_uses_the_selected_key_kind() {
    let render = |key, verb| {
        let mut command = cli();
        if let Some(key) = key {
            command.env("SHUNT_API_KEY", key);
        }
        let output = command.args(["issue", verb, "--help"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let owner = Some("sk-shu-synthetic-owner");
    let run = Some("sk-shr-synthetic-run");
    let integration = Some("sk-she-synthetic-integration");
    for key in [owner, run] {
        assert!(render(key, "create").contains("type Created ="));
        assert!(render(key, "comment").contains("type CommentReceipt ="));
    }
    for (key, verb, expected) in [
        (owner, "comments", "type CommentPage ="),
        (run, "comments", "type AgentCommentPage ="),
        (run, "show", "type AgentIssueView ="),
        (run, "transition", "type ActionReceipt ="),
        (run, "handoff", "type AgentHandoff ="),
        (owner, "usage", "usage: JsonValue | null"),
        (
            owner,
            "actions",
            "route_decision is null with an owner key.",
        ),
        (run, "actions", "Run-key responses omit route_decision."),
        (integration, "actions", "or null when unavailable."),
        (
            integration,
            "transition",
            "The transition response omits route_decision.",
        ),
    ] {
        let contextual = render(key, verb);
        assert!(contextual.contains(expected), "{contextual}");
        assert!(!render(None, verb).contains("JSON Output"));
    }
    for (key, verb, root, has_route) in [
        (owner, "actions", "ExternalWorkflow", true),
        (integration, "actions", "ExternalWorkflow", true),
        (run, "actions", "ClaimWorkflow", false),
        (integration, "transition", "WorkflowView", false),
        (owner, "activate", "WorkflowView", false),
    ] {
        let page = render(key, verb);
        assert_workflow_declarations(&page, root, &[]);
        assert!(page.contains("type StateEntry ="), "{page}");
        assert!(page.contains("workflow_state: WorkflowStateId"), "{page}");
        assert!(page.contains("state_entry_version: number"), "{page}");
        assert!(
            page.contains("{ [K in keyof StateEntry]?: never }"),
            "{page}"
        );
        assert!(page.contains("artifact_gates?:"), "{page}");
        assert!(page.contains("effective_blockers?:"), "{page}");
        assert_eq!(page.contains("route_decision:"), has_route, "{page}");
        assert_eq!(
            page.contains("has_effective_blocker: boolean"),
            key == run,
            "{page}"
        );
    }
    assert!(render(owner, "actions").contains("with issue activate for a backlog issue"));
    assert!(render(owner, "actions").contains("bare number with an owner key"));
    for key in [run, integration] {
        assert!(render(key, "actions").contains("Issue UUID."));
        assert!(!render(key, "actions").contains("bare number"));
    }
    for key in [None, run, integration] {
        assert!(!render(key, "activate").contains("type WorkflowView ="));
    }
    assert!(!render(owner, "show").contains("type AgentIssueView"));
    assert_eq!(
        render(owner, "usage").matches("type JsonValue =").count(),
        1
    );
}

#[tokio::test]
async fn typed_help_is_offline_and_preserves_the_full_parser() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let render = |key: Option<&str>, args: &[&str]| {
        let mut command = cli();
        if let Some(key) = key {
            command.env("SHUNT_API_KEY", key);
        }
        command.env("SHUNT_SERVER", &origin).args(args);
        command
    };
    let help = |output: Output| {
        assert!(output.status.success(), "{:?}", output.stderr);
        assert!(output.stderr.is_empty());
        assert_no_marker(&output);
        String::from_utf8(output.stdout).unwrap()
    };
    for (key, visible, hidden) in [
        (None, "workflow", ""),
        (Some("sk-shu-synthetic-owner"), "project", "run"),
        (Some("sk-she-synthetic-integration"), "workflow", "agent"),
        (Some("sk-shn-synthetic-runner"), "runner", "agent"),
        (Some("sk-shr-synthetic-run"), "issue", "workflow"),
        (Some("synthetic-unknown"), "runner", ""),
    ] {
        let page = help(bounded_output(render(key, &["--help"])).await);
        let entry = |name| {
            page.lines()
                .any(|line| line.split_whitespace().next() == Some(name))
        };
        assert!(entry(visible));
        if !hidden.is_empty() {
            assert!(!entry(hidden));
        }
        if key.is_some_and(|key| key.starts_with("sk-shr-")) {
            assert!(entry("artifact"));
        }
        if key.is_some_and(|key| key.starts_with("sk-shu-")) {
            assert!(entry("runner"));
        }
        if key.is_some_and(|key| key.starts_with("sk-shn-")) {
            for name in ["issue", "workflow", "agent", "run", "serve", "execute"] {
                assert!(!entry(name));
            }
            assert!(entry("backup") && entry("config"));
        }
    }

    let run = Some("sk-shr-synthetic-run");
    let integration = Some("sk-she-synthetic-integration");
    let owner = Some("sk-shu-synthetic-owner");
    for key in [owner, integration, run] {
        let page = help(bounded_output(render(key, &["issue", "--help"])).await);
        let entry = |name| {
            page.lines()
                .any(|line| line.split_whitespace().next() == Some(name))
        };
        assert!(entry("actions"));
        assert!(!entry("workflow"));
        assert_eq!(entry("activate"), key == owner);
    }
    for key in [integration, run] {
        let mut action = render(key, &["issue", "actions", "default/1"]);
        if key == run {
            let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
            action
                .env("SHUNT_AGENT_RUN", id)
                .env("SHUNT_AGENT_EXECUTION", id);
        }
        let result = bounded_output(action).await;
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert_no_marker(&result);
    }
    for mode in ["--help", "-h"] {
        for (key, owner) in [(run, false), (Some("sk-shu-synthetic-owner"), true)] {
            let page = help(bounded_output(render(key, &["artifact", mode])).await);
            let listed = |name| {
                page.lines()
                    .any(|line| line.split_whitespace().next() == Some(name))
            };
            assert!(listed("upload"));
            for verb in [
                "list", "show", "get", "current", "download", "reaffirm", "folder",
            ] {
                assert_eq!(listed(verb), owner, "{verb}: {page}");
            }
        }
    }
    let upload = help(bounded_output(render(run, &["artifact", "upload", "--help"])).await);
    assert!(upload.contains("Agents pass the issue UUID"));
    assert!(upload.contains("type Receipt ="));
    let issue_help = help(bounded_output(render(run, &["issue", "--help"])).await);
    assert!(issue_help.contains("handoff"));
    assert!(
        !issue_help
            .lines()
            .any(|line| line.trim_start().starts_with("move "))
    );
    for args in [&["issue", "show", "--help"][..], &["help", "issue", "show"]] {
        let show = help(bounded_output(render(run, args)).await);
        assert!(!show.contains("--run"));
    }
    for (key, visible, hidden) in [
        (
            owner,
            &["definition"][..],
            &["inspect", "take", "watch"][..],
        ),
        (integration, &["watch"], &["definition", "inspect", "take"]),
    ] {
        let workflow = help(bounded_output(render(key, &["help", "workflow"])).await);
        let entry = |name| {
            workflow
                .lines()
                .any(|line| line.split_whitespace().next() == Some(name))
        };
        assert!(visible.iter().copied().all(entry));
        assert!(!hidden.iter().copied().any(entry));
    }
    for args in [
        &["workflow", "watch", "--help"][..],
        &["workflow", "watch", "--queue", "--help"][..],
    ] {
        let watch = help(bounded_output(render(integration, args)).await);
        for text in [
            "NDJSON Output",
            "Each stdout line is one frame.",
            "ISSUE emits IssueActivity events.",
            "--queue emits ActorEvent events for the configured project.",
            "type WatchFrame =",
            "issue: WorkflowView",
            "issues: Array<ActorIssue>",
            "type WatchEvent = IssueActivity | ActorEvent;",
            r#"{ "membership": "exited", sequence: number, issue_id: string, }"#,
            r#"{ "type": "checkpoint", phase: Phase, through: number, }"#,
        ] {
            assert!(watch.contains(text), "{text} in {watch}");
        }
        assert_workflow_declarations(
            &watch,
            "WatchFrame",
            &[
                "ActorChange",
                "ActorEvent",
                "ActorIssue",
                "IssueActivity",
                "Membership",
                "Phase",
                "WatchEvent",
                "WorkflowView",
            ],
        );
        assert!(!watch.contains("grant_id") && !watch.contains("route_decision"));
    }
    let short = help(bounded_output(render(integration, &["workflow", "watch", "-h"])).await);
    assert!(!short.contains("NDJSON Output"));
    let work_verbs = ["queue", "claim", "actions", "transition"];
    for key in [
        run,
        owner,
        None,
        integration,
        Some("sk-shn-synthetic-runner"),
    ] {
        let page = help(bounded_output(render(key, &["issue", "--help"])).await);
        for verb in work_verbs {
            assert_eq!(
                page.lines()
                    .any(|line| line.split_whitespace().next() == Some(verb)),
                match verb {
                    "actions" => key == run || key == owner || key == integration || key.is_none(),
                    "transition" => key == run || key == integration,
                    _ => key == run,
                },
                "{page}"
            );
        }
    }
    let show = help(bounded_output(render(owner, &["help", "issue", "show"])).await);
    assert!(show.contains("--run"));
    let block = help(bounded_output(render(run, &["issue", "block", "--help"])).await);
    assert!(block.contains("--run-id") && block.contains("--claim-id"));
    let block = help(bounded_output(render(owner, &["issue", "block", "--help"])).await);
    assert!(!block.contains("--run-id") && !block.contains("--claim-id"));

    let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let output = bounded_output(render(run, &["issue", "show", id, "--run", id])).await;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("agent issue show does not support --run")
    );
    let mut wrong_key = render(owner, &["issue", "actions", id]);
    wrong_key
        .env("SHUNT_AGENT_RUN", id)
        .env("SHUNT_AGENT_EXECUTION", id);
    let output = bounded_output(wrong_key).await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires a run key"));
    let mut mixed = render(
        integration,
        &[
            "issue",
            "transition",
            id,
            "complete",
            "--base-version",
            "1",
            "--workflow-revision",
            "2",
        ],
    );
    mixed.env("SHUNT_AGENT_RUN", id);
    let output = bounded_output(mixed).await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("without agent execution context"));
    for (key, context, flags, expected) in [
        (
            owner,
            false,
            &["--parent", id, "--base-version", "1"][..],
            "require an admitted run",
        ),
        (
            run,
            false,
            &["--parent", id, "--base-version", "1"],
            "configure SHUNT_AGENT_RUN",
        ),
        (
            owner,
            true,
            &["--parent", id, "--base-version", "1"],
            "requires a run key",
        ),
        (
            run,
            true,
            &["--parent", id],
            "requires --parent and --base-version",
        ),
        (
            run,
            true,
            &["--parent", id, "--base-version", "1", "--blocks", id],
            "does not accept owner",
        ),
        (
            run,
            true,
            &["--parent", id, "--base-version", "1", "--blocked-by", id],
            "does not accept owner",
        ),
    ] {
        let mut args = vec!["issue", "create", "--task", "fixture"];
        args.extend_from_slice(flags);
        let mut cmd = render(key, &args);
        if context {
            cmd.env("SHUNT_AGENT_RUN", id)
                .env("SHUNT_AGENT_EXECUTION", id);
        }
        let rejected = bounded_output(cmd).await;
        assert!(!rejected.status.success());
        assert!(rejected.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&rejected.stderr).contains(expected),
            "{rejected:?}"
        );
    }
    let mut project_override = render(
        run,
        &[
            "--project",
            "default",
            "issue",
            "create",
            "--task",
            "fixture",
            "--parent",
            id,
            "--base-version",
            "1",
        ],
    );
    project_override
        .env("SHUNT_AGENT_RUN", id)
        .env("SHUNT_AGENT_EXECUTION", id);
    let output = bounded_output(project_override).await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not accept owner"));
    for args in [&["issue", "list", "--json"][..], &["issue", "comments", id]] {
        for (key, execution, expected) in [
            (owner, None, "configure SHUNT_AGENT_EXECUTION"),
            (owner, Some(id), "requires a run key"),
            (run, None, "configure SHUNT_AGENT_EXECUTION"),
        ] {
            let mut request = render(key, args);
            request.env("SHUNT_AGENT_RUN", id);
            if let Some(execution) = execution {
                request.env("SHUNT_AGENT_EXECUTION", execution);
            }
            let output = bounded_output(request).await;
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
        }
    }
    let mut selected = render(run, &["--project", "default", "issue", "list"]);
    selected
        .env("SHUNT_AGENT_RUN", id)
        .env("SHUNT_AGENT_EXECUTION", id);
    let output = bounded_output(selected).await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not support --project"));
    let output = bounded_output(render(
        owner,
        &["--project", "default", "issue", "actions", id],
    ))
    .await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--project is supported only"));
    for key in [owner, integration] {
        let mut partial_actions = render(key, &["issue", "actions", id]);
        partial_actions.env("SHUNT_AGENT_RUN", id);
        let output = bounded_output(partial_actions).await;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("configure SHUNT_AGENT_EXECUTION")
        );
    }
    let mut partial = render(owner, &["issue", "show", id]);
    partial.env("SHUNT_AGENT_RUN", id);
    let output = bounded_output(partial).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("configure SHUNT_AGENT_EXECUTION"));
    let output = bounded_output(render(
        Some("sk-shu-synthetic-\nunsafe"),
        &["issue", "show", id],
    ))
    .await;
    assert!(!output.status.success());
    assert_no_marker(&output);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn missing_command_help_uses_key_kind_and_retains_usage_error_status() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    for (key, args, visible, hidden) in [
        (
            "sk-shr-synthetic-run",
            &[][..],
            &["issue"][..],
            &["agent", "run", "runner", "project", "workflow"][..],
        ),
        (
            "sk-shn-synthetic-runner",
            &[],
            &["runner", "backup", "config"],
            &["agent", "run", "issue", "workflow", "serve"],
        ),
        (
            "sk-shr-synthetic-run",
            &["issue"],
            &[
                "queue",
                "claim",
                "actions",
                "transition",
                "list",
                "comments",
                "create",
            ],
            &["activate"],
        ),
        (
            "sk-shn-synthetic-runner",
            &["backup"],
            &["create", "verify", "restore"],
            &[],
        ),
    ] {
        let mut command = cli();
        command.env("SHUNT_API_KEY", key).args(args);
        let output = bounded_output(command).await;
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert_no_marker(&output);

        let page = String::from_utf8(output.stderr).unwrap();
        let (_, commands) = page.split_once("Commands:").unwrap();
        let entry = |name| {
            commands
                .lines()
                .take_while(|line| *line != "Options:")
                .any(|line| line.split_whitespace().next() == Some(name))
        };
        assert!(visible.iter().copied().all(entry), "{page}");
        assert!(!hidden.iter().copied().any(entry), "{page}");
    }
    for key in [None, Some("sk-shr-synthetic-run")] {
        let no_subcommand = || {
            let mut command = cli();
            if let Some(key) = key {
                command.env("SHUNT_API_KEY", key);
            }
            command
        };
        let mut configured = no_subcommand();
        configured.env("SHUNT_SERVER", &origin);
        let plain = bounded_output(no_subcommand()).await;
        let overridden = bounded_output(configured).await;
        assert_eq!(plain.status.code(), Some(2));
        assert_eq!(overridden.status, plain.status);
        assert_eq!(overridden.stdout, plain.stdout);
        assert_eq!(overridden.stderr, plain.stderr);
        assert_no_marker(&overridden);
    }

    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn typed_placeholders_are_forwarded_verbatim() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let sent = sent.clone();
            async move {
                sent.send((uri, headers["authorization"].as_bytes().to_vec()))
                    .unwrap();
                StatusCode::FORBIDDEN
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    for (key, args, path) in [
        (
            "sk-shu-synthetic-owner.+=!",
            &["issue", "show", id][..],
            format!("/v1/issues/{id}"),
        ),
        (
            "sk-she-synthetic-integration.*",
            &["issue", "actions", id],
            format!("/v1/issues/{id}/workflow"),
        ),
        (
            "sk-shn-synthetic-runner!?",
            &["runner", "--", "/bin/true"],
            "/v1/runner/holds".into(),
        ),
        (
            "sk-shr-synthetic-non-hex",
            &["issue", "show", id],
            format!("/v1/issues/{id}"),
        ),
    ] {
        let mut command = cli();
        command
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", &origin)
            .args(args);
        if key.starts_with("sk-shr-") {
            command
                .env("SHUNT_AGENT_RUN", id)
                .env("SHUNT_AGENT_EXECUTION", id);
        }
        let output = bounded_output(command).await;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 403"));
        assert_no_marker(&output);
        let (uri, value) = received.try_recv().unwrap();
        assert_eq!(uri.path(), path);
        assert_eq!(value, format!("Bearer {key}").as_bytes());
        if key.starts_with("sk-shr-") {
            assert_eq!(
                uri.query().unwrap(),
                format!("run_id={id}&execution_id={id}")
            );
        } else {
            assert!(uri.query().is_none());
        }
    }
    server.abort();
}

#[test]
fn owner_history_help_distinguishes_issue_and_run_shapes() {
    let render = |key: Option<&str>, args: &[&str], flag| {
        let mut command = cli();
        if let Some(key) = key {
            command.env("SHUNT_API_KEY", key);
        }
        let result = command.args(args).arg(flag).output().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(result.stderr.is_empty(), "{result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    let owner = Some("sk-shu-synthetic-owner");
    let show = ["issue", "show"];
    let history = ["agent", "history"];
    let detail = render(owner, &show, "--help");
    assert!(detail.contains("Without --run, returns OwnerIssueDetail."));
    assert!(detail.contains("With --run, returns IssueRunHistory"));
    for fragment in [
        "type OwnerIssueDetail =",
        "type IssueRunHistory =",
        "type IssueBoundAttempt =",
        "transition_evidence?: TransitionEvidence",
        "claim: IssueClaim | null",
        "run: IssueBoundAttempt | null",
        "withdrawn?: true",
        "prompt_versions?: Array<PromptVersion>",
        "journal_revision?: number",
        "policy_revision?: number",
        "raw: JsonValue",
    ] {
        assert!(
            detail.contains(fragment),
            "{fragment:?} missing from {detail}"
        );
    }
    for shared in [
        "AgentHistory",
        "Repository",
        "Receipt",
        "Usage",
        "JsonValue",
    ] {
        assert_eq!(detail.matches(&format!("type {shared} =")).count(), 1);
    }
    assert_eq!(detail, render(owner, &show, "--help"));
    let agent = render(owner, &history, "--help");
    for fragment in [
        "type AgentHistory =",
        "activity_cutoff: number | null",
        "launch_context: ResolvedLaunchContext | null",
        "settlement: Receipt | null",
        "handoff: Handoff | null",
        "raw: JsonValue",
    ] {
        assert!(
            agent.contains(fragment),
            "{fragment:?} missing from {agent}"
        );
    }
    assert!(!agent.contains("type OwnerIssueDetail ="));
    assert_eq!(agent, render(owner, &history, "--help"));
    let run = Some("sk-shr-synthetic-run");
    assert!(render(run, &show, "--help").contains("type AgentIssueView ="));
    for args in [&show, &history] {
        assert!(!render(owner, args, "-h").contains("JSON Output"));
        assert!(!render(None, args, "--help").contains("JSON Output"));
        assert!(!render(run, args, "--help").contains("type AgentHistory ="));
    }
}

#[test]
fn active_agent_list_help_describes_json_only_for_owner() {
    let help = |key: &str, args: &[&str]| {
        let output = cli().env("SHUNT_API_KEY", key).args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let owner = "sk-shu-synthetic-owner";
    let long = help(owner, &["agent", "list", "--help"]);
    for fragment in [
        "JSON Output",
        "type ActiveAgentRuns = Array<ActiveAgentRun>",
        "type ActiveAgentRun =",
        "status: ActiveAgentStatus",
        "\"stop_pending\"",
    ] {
        assert!(long.contains(fragment), "{fragment:?} missing from {long}");
    }
    assert!(!help(owner, &["agent", "list", "-h"]).contains("JSON Output"));
    for key in [
        "sk-shr-synthetic-run",
        "sk-shn-synthetic-runner",
        "sk-she-synthetic-integration",
    ] {
        assert!(!help(key, &["agent", "list", "--help"]).contains("JSON Output"));
    }
}

#[test]
fn runner_pickup_help_separates_owner_controls_from_daemon_options() {
    let help = |key: &str, args: &[&str]| {
        let output = cli().env("SHUNT_API_KEY", key).args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let owner = "sk-shu-pickup-help-owner";
    let runner = "sk-shn-pickup-help-runner";
    let controls = help(owner, &["runner", "--help"]);
    assert!(
        controls.contains("Show whether runner pickup is paused"),
        "{controls}"
    );
    assert!(
        controls.contains("Pause new work on the runner"),
        "{controls}"
    );
    assert!(
        controls.contains("Resume new work on the runner"),
        "{controls}"
    );
    assert!(!controls.contains("--enable-agent"), "{controls}");
    let daemon = help(runner, &["runner", "--help"]);
    assert!(daemon.contains("--enable-agent"), "{daemon}");
    assert!(daemon.contains("Trusted local command"), "{daemon}");
    assert!(!daemon.contains("Pause new work"), "{daemon}");
    for verb in ["show", "pause", "resume"] {
        let command = help(owner, &["runner", verb, "--help"]);
        assert!(command.contains("type Pickup ="), "{command}");
        assert!(command.contains("revision: number"), "{command}");
        assert!(!help(runner, &["runner", verb, "--help"]).contains("JSON Output"));
    }
}

#[test]
fn utility_json_help_uses_config_restore_usage_and_assignment_types() {
    let render = |args: &[&str], flag| {
        let output = cli()
            .env("SHUNT_API_KEY", "sk-shu-utility-help-fixture")
            .args(args)
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(!help.contains("sk-shu-utility-help-fixture"));
        help
    };

    for (args, expected) in [
        (
            &["config"][..],
            &[
                "JSON Output (--json)",
                "type ConfigReport",
                "kind: Kind | null",
                "type Kind",
            ][..],
        ),
        (
            &["restore", "status"],
            &["type RestoreStatus", "restore_id: string | null"],
        ),
        (
            &["restore", "activate"],
            &["type RestoreStatus", "restore_id: string | null"],
        ),
        (
            &["usage", "export"],
            &[
                "type UsagePage",
                "type SettledRun",
                "next_cursor: string | null",
                "usage: JsonValue | null",
                "type JsonValue",
            ],
        ),
        (
            &["execute"],
            &[
                "JSON Input (stdin)",
                "type Assignment",
                "run_id: string",
                "run_key: string",
                "model: string",
                "effort: string",
                "plain text",
            ],
        ),
    ] {
        let long = render(args, "--help");
        for fragment in expected {
            assert!(long.contains(fragment), "{fragment:?} missing from {long}");
        }
        let short = render(args, "-h");
        assert!(!short.contains("JSON Input") && !short.contains("JSON Output"));
    }
    assert!(!render(&["execute"], "--help").contains("JSON Output"));
}
