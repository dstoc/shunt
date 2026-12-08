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

#[tokio::test]
async fn instance_list_makes_one_request_to_the_deployment_origin() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let sent = sent.clone();
            async move {
                sent.send((method, uri, headers["authorization"].clone()))
                    .unwrap();
                Json(json!(["lab", "work"]))
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    for (selected, args) in [
        (None, vec!["instance", "list"]),
        (Some("not-a-member"), vec!["instance", "list"]),
        (
            Some("not-a-member"),
            vec!["--instance", "not-registered", "instance", "list"],
        ),
    ] {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", "sk-shu-fixture");
        if let Some(id) = selected {
            command.env("SHUNT_INSTANCE", id);
        }
        command.args(args);
        assert_eq!(
            parse_report(bounded_output(command).await),
            json!(["lab", "work"])
        );
        let (method, uri, bearer) = received.try_recv().unwrap();
        assert_eq!(method, Method::GET);
        assert_eq!(uri.to_string(), "/v1/instances");
        assert_eq!(bearer, "Bearer sk-shu-fixture");
        assert!(
            received.try_recv().is_err(),
            "instance list made an extra request"
        );
    }
    server.abort();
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

#[test]
fn artifact_attach_requires_one_source_and_rejects_run_and_runner_folder_uploads() {
    const ISSUE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let sources: [&[&str]; 5] = [
        &["--file", "not-a-file"],
        &["--folder", "not-a-folder"],
        &["--text"],
        &["--link", "https://example.invalid/evidence"],
        &["--pull-request", "https://example.invalid/pull/42"],
    ];
    let attach = || {
        let mut command = cli();
        command.env("SHUNT_API_KEY", "sk-shu-fixture-only").args([
            "artifact",
            "attach",
            ISSUE,
            "proof",
            "--base-version",
            "1",
        ]);
        command
    };
    let missing = attach().output().unwrap();
    assert_eq!(missing.status.code(), Some(2), "{missing:?}");
    for (i, source) in sources.iter().enumerate() {
        for other in &sources[i + 1..] {
            let multiple = attach().args(*source).args(*other).output().unwrap();
            assert_eq!(multiple.status.code(), Some(2), "{multiple:?}");
            assert!(String::from_utf8_lossy(&multiple.stderr).contains("cannot be used with"));
        }
    }
    let wrong_flag = attach()
        .args(sources[1])
        .args(["--content-type", "text/markdown"])
        .output()
        .unwrap();
    assert_eq!(wrong_flag.status.code(), Some(2), "{wrong_flag:?}");

    for key in ["sk-shr-fixture-only", "sk-shn-fixture-only"] {
        let folder = attach()
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_AGENT_RUN", ISSUE)
            .env("SHUNT_AGENT_EXECUTION", ISSUE)
            .args(sources[1])
            .output()
            .unwrap();
        assert!(!folder.status.success() && folder.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&folder.stderr);
        assert!(stderr.contains("--folder is unavailable with this credential"));
    }
    let empty = tempfile::tempdir().unwrap();
    let integration = attach()
        .env("SHUNT_API_KEY", "sk-she-fixture-only")
        .env("SHUNT_PROJECT", "work/default")
        .arg("--folder")
        .arg(empty.path().join("missing"))
        .output()
        .unwrap();
    assert!(!integration.status.success() && integration.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&integration.stderr);
    assert!(stderr.contains("read source directory"));

    for args in [
        &["artifact", "upload"][..],
        &["artifact", "folder", "upload"],
    ] {
        let retired = cli().args(args).output().unwrap();
        assert_eq!(retired.status.code(), Some(2), "{retired:?}");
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
async fn scoped_move_uses_one_request_for_owner_and_integration() {
    const STATE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const WORKFLOW: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, Json(body): Json<Value>| {
                let sender = sender.clone();
                async move {
                    sender
                        .send((
                            method,
                            uri.to_string(),
                            headers["authorization"].clone(),
                            body,
                        ))
                        .unwrap();
                    StatusCode::NO_CONTENT
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });

    for (key, explicit, reference) in [
        ("sk-shu-fixture-only", false, "lab/ops/42"),
        ("sk-she-fixture-only", true, "42"),
    ] {
        let mut command = cli();
        command
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_PROJECT", "wrong");
        if explicit {
            command.args(["--project", "lab/ops"]);
        }
        command.args([
            "issue",
            "move",
            reference,
            "--state",
            STATE,
            "--base-version",
            "2",
            "--workflow-id",
            WORKFLOW,
        ]);
        let out = bounded_output(command).await;
        assert!(out.status.success(), "{out:?}");
        assert!(out.stdout.is_empty());
        let (method, path, auth, body) = received.try_recv().unwrap();
        assert_eq!(method, Method::POST);
        assert_eq!(path, "/instances/lab/v1/projects/ops/issues/42/move");
        assert_eq!(auth, format!("Bearer {key}"));
        assert_eq!(
            body,
            json!({"state":STATE,"base_version":2,"workflow_id":WORKFLOW})
        );
        assert!(received.try_recv().is_err());
    }
    let mut stale = cli();
    stale
        .env("SHUNT_API_KEY", "sk-she-fixture-only")
        .env("SHUNT_SERVER", &origin)
        .args([
            "issue",
            "move",
            "lab/ops/42",
            "--state",
            STATE,
            "--base-version",
            "2",
            "--workflow-revision",
            "1",
        ]);
    let out = bounded_output(stale).await;
    assert_eq!(out.status.code(), Some(2));
    assert!(received.try_recv().is_err());
    server.abort();
}

#[tokio::test]
async fn project_ids_are_sent_directly_and_issue_show_uses_one_request() {
    const NAME: &str = "Ops / Night Shift";
    const WORKFLOW: &str = "5dfad185-68e4-4a37-9ded-f2996f309830";
    const ISSUE: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    const FOREIGN: &str = "5dfad185-68e4-4a37-9ded-f2996f309839";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (observed, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
            let observed = observed.clone();
            async move {
                observed.send((method.clone(), uri.to_string())).unwrap();
                if uri.path() == format!("/v1/agents/{ISSUE}/issues/42/handoff") {
                    assert_eq!(method, Method::POST);
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(body, json!({"execution_id":FOREIGN,"base_version":2}));
                }
                match uri.path() {
                    "/instances/lab/v1/projects/ops-7/issues/42"
                        if headers
                            .get("authorization")
                            .is_some_and(|value| value == "Bearer sk-shu-denied") =>
                    {
                        (StatusCode::FORBIDDEN, Json(json!({})))
                    }
                    "/instances/lab/v1/projects/ops-7/issues/42" if method == Method::GET => (
                        StatusCode::OK,
                        Json(json!({
                            "issue_id": ISSUE,
                            "effective_status": "ready",
                            "route": {"kind":"external_actor","actor":"ci"},
                            "pickup_hold_reason": null,
                        })),
                    ),
                    "/instances/lab/v1/projects/missing/issues" => (StatusCode::NOT_FOUND, Json(json!({}))),
                    "/instances/lab/v1/projects/ops-7/issues" if method == Method::POST => {
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        let forbidden = ["blocked_by", "blocks"].into_iter().any(|field|
                            body[field].as_array().is_some_and(|refs| refs.iter().any(|item| item == "default/42" || item == FOREIGN))
                        ) || body["duplicate_of"] == "default/42";
                        if forbidden {
                            (StatusCode::NOT_FOUND, Json(json!({})))
                        } else if body["title"] == "single request" {
                            assert_eq!(body["blocked_by"], json!(["42"]));
                            assert_eq!(body["blocks"], json!(["ops-7/43"]));
                            assert_eq!(body["duplicate_of"], ISSUE);
                            assert!(body.get("workflow_id").is_none());
                            (StatusCode::OK, Json(json!({"issue_id": ISSUE})))
                        } else if body["title"] == "alternate workflow" {
                            assert_eq!(body["workflow_id"], WORKFLOW);
                            (StatusCode::OK, Json(json!({"issue_id": ISSUE})))
                        } else {
                            (StatusCode::OK, Json(json!({"items":[],"next_cursor":null})))
                        }
                    }
                    "/v1/issues/43/blockers/42" | "/instances/lab/v1/issues/43/blockers/42" | "/instances/lab/v1/issues/43/blockers/999" => {
                        let status = if uri.path().ends_with("/999") {
                            StatusCode::NOT_FOUND
                        } else {
                            StatusCode::NO_CONTENT
                        };
                        (status, Json(json!(null)))
                    }
                    path if path == format!("/instances/lab/v1/projects/ops-7/issues/{FOREIGN}/duplicate") => {
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(body, json!({"action":"add","target":"42"}));
                        (StatusCode::NO_CONTENT, Json(json!(null)))
                    }
                    "/v1/projects/auto/issues/42/duplicate" => {
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(body, json!({"action":"move","from":"ops-7/43","to":FOREIGN}));
                        (StatusCode::NO_CONTENT, Json(json!(null)))
                    }
                    "/instances/lab/v1/projects/ops-7/issues/42/duplicate" => {
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(body, json!({"action":"move","from":FOREIGN,"to":"43"}));
                        (StatusCode::NO_CONTENT, Json(json!(null)))
                    }
                    path if path == format!("/v1/projects/wrong/issues/{ISSUE}") => (
                        StatusCode::NOT_FOUND, Json(json!({})),
                    ),
                    "/instances/lab/v1/projects/ops-7/issues" if uri.query() == Some("number=42") => (
                        StatusCode::OK,
                        Json(json!({"items":[{"number":42,"issue_id":ISSUE}],"next_cursor":null})),
                    ),
                    "/instances/lab/v1/projects/ops-7/issues/42/folders" => (
                        StatusCode::OK,
                        Json(json!({"version_id":FOREIGN,"version":1,"issue_version":2})),
                    ),
                    path if path == format!("/instances/lab/v1/projects/ops-7/issues/{ISSUE}/artifacts") || path == "/instances/lab/v1/projects/ops-7/issues/42/artifacts" => (
                        StatusCode::OK,
                        Json(json!({"version_id":FOREIGN,"version":1,"issue_version":2,"kind":"folder","content_type":null})),
                    ),
                    "/instances/lab/v1/projects/ops-7/issues/42/artifacts/versions" => (
                        StatusCode::OK,
                        Json(json!({"name":"proof", "current":{
                            "version_id":FOREIGN,"version":1,"issue_version":2,"kind":"folder","content_type":null,
                            "manifest":[{"path":"one.txt","bytes":1,"sha256":"0".repeat(64)}]
                        }, "history":[], "next_before":null})),
                    ),
                    "/instances/lab/v1/projects/ops-7/issues/42/artifacts/reaffirm" => {
                        let actual: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(actual, json!({"name":"proof","source_version":FOREIGN,"request_id":ISSUE,"base_version":2}));
                        (StatusCode::OK, Json(json!({"version_id":ISSUE,"version":2,"issue_version":3})))
                    }
                    path if path == format!("/instances/lab/v1/projects/ops-7/issues/42/folders/{FOREIGN}") => (
                        StatusCode::OK,
                        Json(json!([{"path":"one.txt","bytes":1,"sha256":"0".repeat(64)}])),
                    ),
                    path if path == format!("/instances/lab/v1/projects/ops-7/issues/42/folders/{FOREIGN}/member") => (
                        StatusCode::NOT_FOUND, Json(json!({})),
                    ),
                    path if path == format!("/instances/lab/v1/projects/ops-7/issues/{ISSUE}")
                        && method == Method::PATCH => (StatusCode::NO_CONTENT, Json(json!(null))),
                    path if path == format!("/instances/lab/v1/projects/ops-7/issues/{FOREIGN}") => (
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
    let mut create = cli();
    create
        .env("SHUNT_API_KEY", "sk-she-fixture-only")
        .env("SHUNT_SERVER", &origin)
        .env("SHUNT_PROJECT", "lab/default")
        .args([
            "--project",
            "lab/ops-7",
            "issue",
            "create",
            "--title",
            "single request",
            "--blocked-by",
            "42",
            "--blocks",
            "lab/ops-7/43",
            "--duplicate-of",
            ISSUE,
        ]);
    assert_eq!(
        parse_report(bounded_output(create).await)["issue_id"],
        ISSUE
    );
    expect(&[(Method::POST, "/instances/lab/v1/projects/ops-7/issues")]);

    let mut selected = owner();
    selected.args([
        "--project",
        "lab/ops-7",
        "issue",
        "create",
        "--title",
        "alternate workflow",
        "--workflow-id",
        WORKFLOW,
    ]);
    assert_eq!(
        parse_report(bounded_output(selected).await)["issue_id"],
        ISSUE
    );
    expect(&[(Method::POST, "/instances/lab/v1/projects/ops-7/issues")]);
    for (explicit, environment) in [(None, "lab/ops-7"), (Some("lab/ops-7"), "lab/default")] {
        for (operation, method) in [
            (&["issue", "list", "--json"][..], Method::GET),
            (&["issue", "create", "--title", "fixture"][..], Method::POST),
        ] {
            let mut request = owner();
            if let Some(selector) = explicit {
                request.args(["--project", selector]);
            }
            request.env("SHUNT_PROJECT", environment).args(operation);
            assert_eq!(
                parse_report(bounded_output(request).await),
                json!({"items":[],"next_cursor":null})
            );
            expect(&[(method, "/instances/lab/v1/projects/ops-7/issues")]);
        }
    }

    let reference = "lab/ops-7/42";
    for (args, setting) in [
        (&["issue", "show", reference][..], "lab/default"),
        (&["issue", "show", "42"][..], "lab/ops-7"),
        (
            &["--project", "lab/ops-7", "issue", "show", "42"][..],
            "lab/default",
        ),
    ] {
        let mut show = owner();
        show.env("SHUNT_PROJECT", setting).args(args);
        let view = parse_report(bounded_output(show).await);
        assert_eq!(view["effective_status"], "ready");
        assert_eq!(view["route"], json!({"kind":"external_actor","actor":"ci"}));
        assert!(view["pickup_hold_reason"].is_null());
        expect(&[(Method::GET, "/instances/lab/v1/projects/ops-7/issues/42")]);
    }

    for (setting, error) in [
        (None, "select a project as instance/project"),
        (Some(""), "invalid project ID"),
        (Some("auto"), "reserved"),
    ] {
        let mut invalid = owner();
        if let Some(setting) = setting {
            invalid.env("SHUNT_PROJECT", setting);
        }
        invalid.args(["issue", "show", "42"]);
        let output = bounded_output(invalid).await;
        assert!(!output.status.success() && output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(error),
            "{output:?}"
        );
        expect(&[]);
    }

    let mut show = owner();
    show.env("SHUNT_PROJECT", "lab/ops-7")
        .args(["issue", "show", ISSUE]);
    parse_report(bounded_output(show).await);
    expect(&[(
        Method::GET,
        &format!("/instances/lab/v1/projects/ops-7/issues/{ISSUE}"),
    )]);
    let mut scoped_uuid = owner();
    scoped_uuid.env("SHUNT_PROJECT", "missing").args([
        "--project",
        "lab/ops-7",
        "issue",
        "show",
        ISSUE,
    ]);
    parse_report(bounded_output(scoped_uuid).await);
    expect(&[(
        Method::GET,
        &format!("/instances/lab/v1/projects/ops-7/issues/{ISSUE}"),
    )]);
    for selector in ["auto", "Ops / West"] {
        let mut invalid = owner();
        invalid.args(["--project", selector, "issue", "show", ISSUE]);
        assert!(!bounded_output(invalid).await.status.success());
        expect(&[]);
    }
    for reference in [ISSUE, "42"] {
        let mut history = owner();
        history.args([
            "--project",
            "lab/ops-7",
            "issue",
            "show",
            reference,
            "--run",
            FOREIGN,
        ]);
        parse_report(bounded_output(history).await);
        expect(&[(
            Method::GET,
            &format!("/instances/lab/v1/projects/ops-7/issues/{reference}/runs/{FOREIGN}"),
        )]);
    }
    for (ambient, issue) in [("lab/default", reference), ("lab/ops-7", "42")] {
        let mut actions = owner();
        actions
            .env("SHUNT_PROJECT", ambient)
            .args(["issue", "actions", issue]);
        parse_report(bounded_output(actions).await);
        expect(&[(
            Method::GET,
            "/instances/lab/v1/projects/ops-7/issues/42/workflow",
        )]);
    }
    let action_args = [
        "issue",
        "transition",
        "lab/ops-7/42",
        "complete",
        "--base-version",
        "2",
        "--workflow-revision",
        "3",
    ];
    let mut transition = owner();
    transition.args(action_args);
    parse_report(bounded_output(transition).await);
    expect(&[(
        Method::POST,
        "/instances/lab/v1/projects/ops-7/issues/42/transition/complete",
    )]);
    let mut by_uuid = owner();
    by_uuid.env("SHUNT_PROJECT", "ignored").args([
        "--project",
        "lab/ops-7",
        "issue",
        "actions",
        ISSUE,
    ]);
    parse_report(bounded_output(by_uuid).await);
    expect(&[(
        Method::GET,
        &format!("/instances/lab/v1/projects/ops-7/issues/{ISSUE}/workflow"),
    )]);
    let mut by_uuid = owner();
    by_uuid.env("SHUNT_PROJECT", "ignored").args([
        "--project",
        "lab/ops-7",
        "issue",
        "transition",
        ISSUE,
        "complete",
        "--base-version",
        "2",
        "--workflow-revision",
        "3",
    ]);
    parse_report(bounded_output(by_uuid).await);
    expect(&[(
        Method::POST,
        &format!("/instances/lab/v1/projects/ops-7/issues/{ISSUE}/transition/complete"),
    )]);
    for (args, method, suffix) in [
        (
            &["issue", "actions", "lab/ops-7/42"][..],
            Method::GET,
            "workflow",
        ),
        (&action_args[..], Method::POST, "action"),
    ] {
        let mut cmd = owner();
        cmd.env("SHUNT_API_KEY", "sk-shr-fixture-only")
            .env("SHUNT_AGENT_RUN", ISSUE)
            .env("SHUNT_AGENT_EXECUTION", FOREIGN)
            .env("SHUNT_PROJECT", "not-ops")
            .args(args);
        parse_report(bounded_output(cmd).await);
        let query = if method == Method::GET {
            format!("execution_id={FOREIGN}&project=ops-7")
        } else {
            "project=ops-7".to_owned()
        };
        expect(&[(
            method,
            &format!("/v1/agents/{ISSUE}/issues/42/{suffix}?{query}"),
        )]);
    }
    let mut handoff = owner();
    handoff
        .env("SHUNT_API_KEY", "sk-shr-fixture-only")
        .env("SHUNT_AGENT_RUN", ISSUE)
        .env("SHUNT_AGENT_EXECUTION", FOREIGN)
        .env("SHUNT_PROJECT", "ignored")
        .args(["issue", "handoff", "lab/ops-7/42", "--base-version", "2"]);
    parse_report(bounded_output(handoff).await);
    expect(&[(
        Method::POST,
        &format!("/v1/agents/{ISSUE}/issues/42/handoff?project=ops-7"),
    )]);
    let mut actions = owner();
    actions.args(["issue", "actions", ISSUE]);
    assert!(!bounded_output(actions).await.status.success());
    expect(&[]);

    for (verb, suffix) in [("show", ""), ("usage", "/usage")] {
        for (ambient, issue) in [("lab/default", reference), ("lab/ops-7", "42")] {
            let mut detail = owner();
            detail
                .env("SHUNT_PROJECT", ambient)
                .args(["issue", verb, issue, "--run", FOREIGN]);
            parse_report(bounded_output(detail).await);
            expect(&[(
                Method::GET,
                &format!("/instances/lab/v1/projects/ops-7/issues/42/runs/{FOREIGN}{suffix}"),
            )]);
        }
        let mut detail = owner();
        detail
            .env("SHUNT_PROJECT", "lab/ops-7")
            .args(["issue", verb, ISSUE, "--run", FOREIGN]);
        parse_report(bounded_output(detail).await);
        expect(&[(
            Method::GET,
            &format!("/instances/lab/v1/projects/ops-7/issues/{ISSUE}/runs/{FOREIGN}{suffix}"),
        )]);
    }

    for (args, path) in [
        (
            &["project", "show"][..],
            "/instances/lab/v1/projects/ops-7/pickup",
        ),
        (
            &["context", "list"],
            "/instances/lab/v1/projects/ops-7/context/items",
        ),
        (
            &["usage", "export", "--since", "1", "--until", "2"],
            "/instances/lab/v1/projects/ops-7/runs/usage?since=1&until=2",
        ),
    ] {
        let mut command = owner();
        command.env("SHUNT_PROJECT", "lab/ops-7").args(args);
        parse_report(bounded_output(command).await);
        expect(&[(Method::GET, path)]);
    }

    for (args, method) in [
        (&["issue", "comments", "42"][..], Method::GET),
        (
            &["issue", "comment", "42", "--blind", "--body", "note"],
            Method::POST,
        ),
    ] {
        let mut comment = owner();
        comment.env("SHUNT_PROJECT", "lab/ops-7").args(args);
        parse_report(bounded_output(comment).await);
        expect(&[(
            method,
            "/instances/lab/v1/projects/ops-7/issues/42/comments",
        )]);
    }
    for (args, method, target) in [
        (
            &["issue", "comments", "42", "--after", "3"][..],
            Method::GET,
            "/v1/projects/auto/issues/42/comments",
        ),
        (
            &[
                "issue",
                "comment",
                "lab/ops-7/42",
                "--blind",
                "--body",
                "note",
            ][..],
            Method::POST,
            "/v1/projects/ops-7/issues/42/comments",
        ),
    ] {
        let mut run = owner();
        run.env("SHUNT_PROJECT", "ignored")
            .env("SHUNT_API_KEY", "sk-shr-fixture-only")
            .env("SHUNT_AGENT_RUN", ISSUE)
            .env("SHUNT_AGENT_EXECUTION", FOREIGN)
            .args(args);
        parse_report(bounded_output(run).await);
        let after = if method == Method::GET {
            "&after=3"
        } else {
            ""
        };
        expect(&[(
            method,
            &format!("{target}?run_id={ISSUE}&execution_id={FOREIGN}{after}"),
        )]);
    }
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

    for (reference, path) in [
        ("42", "/v1/projects/auto/issues/42".to_owned()),
        ("ops-7/42", "/v1/projects/ops-7/issues/42".to_owned()),
        (ISSUE, format!("/v1/issues/{ISSUE}")),
    ] {
        let mut agent = owner();
        agent
            .env("SHUNT_PROJECT", "ambient-ignored")
            .env("SHUNT_API_KEY", "sk-shr-synthetic-project-fixture")
            .env("SHUNT_AGENT_RUN", ISSUE)
            .env("SHUNT_AGENT_EXECUTION", FOREIGN)
            .args(["issue", "show", reference]);
        parse_report(bounded_output(agent).await);
        expect(&[(
            Method::GET,
            &format!("{path}?run_id={ISSUE}&execution_id={FOREIGN}"),
        )]);
    }

    for (selector, success) in [("ops-7", true), ("wrong", false)] {
        let mut agent = owner();
        agent
            .env("SHUNT_API_KEY", "sk-shr-synthetic-project-fixture")
            .env("SHUNT_AGENT_RUN", ISSUE)
            .env("SHUNT_AGENT_EXECUTION", FOREIGN)
            .args(["--project", selector, "issue", "show", ISSUE]);
        let output = bounded_output(agent).await;
        assert_eq!(output.status.success(), success, "{output:?}");
        if !success {
            assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 404"));
        }
        expect(&[(
            Method::GET,
            &format!(
                "/v1/projects/{selector}/issues/{ISSUE}?run_id={ISSUE}&execution_id={FOREIGN}"
            ),
        )]);
    }

    for (ambient, issue) in [("lab/default", reference), ("lab/ops-7", "42")] {
        let mut revoke = owner();
        revoke
            .env("SHUNT_PROJECT", ambient)
            .args(["issue", "revoke", issue, "--claim", FOREIGN]);
        assert!(bounded_output(revoke).await.status.success());
        expect(&[(
            Method::POST,
            &format!("/instances/lab/v1/projects/ops-7/issues/42/claims/{FOREIGN}/revoke"),
        )]);
    }
    let mut revoke = owner();
    revoke
        .env("SHUNT_PROJECT", "lab/ops-7")
        .args(["issue", "revoke", ISSUE, "--claim", FOREIGN]);
    assert!(bounded_output(revoke).await.status.success());
    expect(&[(
        Method::POST,
        &format!("/instances/lab/v1/projects/ops-7/issues/{ISSUE}/claims/{FOREIGN}/revoke"),
    )]);

    let mut folder_current = owner();
    folder_current
        .env("SHUNT_PROJECT", "lab/ops-7")
        .args(["artifact", "current", "42", "proof"]);
    assert!(bounded_output(folder_current).await.status.success());
    let folders = "/instances/lab/v1/projects/ops-7/issues/42/folders";
    let artifacts = "/instances/lab/v1/projects/ops-7/issues/42/artifacts";
    expect(&[(
        Method::GET,
        "/instances/lab/v1/projects/ops-7/issues/42/artifacts?name=proof",
    )]);

    let version = format!("{folders}/{FOREIGN}");
    let mut folder_show = owner();
    folder_show
        .env("SHUNT_PROJECT", "lab/default")
        .args(["artifact", "show", reference, "proof", "--json"]);
    assert!(bounded_output(folder_show).await.status.success());
    expect(&[(
        Method::GET,
        "/instances/lab/v1/projects/ops-7/issues/42/artifacts/versions?name=proof",
    )]);

    let mut list = owner();
    list.env("SHUNT_PROJECT", "lab/default").args([
        "artifact",
        "list",
        "lab/ops-7/42",
        "--after",
        "proof",
        "--json",
    ]);
    parse_report(bounded_output(list).await);
    expect(&[(
        Method::GET,
        "/instances/lab/v1/projects/ops-7/issues/42/artifacts/names?after=proof",
    )]);

    let mut list_by_uuid = owner();
    list_by_uuid
        .env("SHUNT_PROJECT", "lab/ops-7")
        .args(["artifact", "list", ISSUE, "--json"]);
    parse_report(bounded_output(list_by_uuid).await);
    expect(&[(
        Method::GET,
        &format!("/instances/lab/v1/projects/ops-7/issues/{ISSUE}/artifacts/names"),
    )]);

    let mut reaffirm = owner();
    reaffirm.env("SHUNT_PROJECT", "lab/ops-7").args([
        "artifact",
        "reaffirm",
        "42",
        "proof",
        FOREIGN,
        "--base-version",
        "2",
        "--request-id",
        ISSUE,
    ]);
    assert_eq!(parse_report(bounded_output(reaffirm).await)["version"], 2);
    expect(&[(
        Method::POST,
        "/instances/lab/v1/projects/ops-7/issues/42/artifacts/reaffirm",
    )]);

    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("one.txt"), "fixture").unwrap();
    let mut folder_upload = owner();
    folder_upload
        .env("SHUNT_PROJECT", "lab/ops-7")
        .args(["artifact", "attach", "42", "proof", "--folder"])
        .arg(&source)
        .args(["--base-version", "1", "--request-id", FOREIGN]);
    let output = bounded_output(folder_upload).await;
    assert!(output.status.success(), "{output:?}");
    expect(&[(
        Method::POST,
        &format!("{folders}?name=proof&request_id={FOREIGN}&base_version=1"),
    )]);

    let out = root.path().join("proof");
    let mut folder_download = owner();
    folder_download
        .env("SHUNT_PROJECT", "lab/ops-7")
        .args(["artifact", "get", "42", "proof", "--version", "1", "--out"])
        .arg(&out);
    let output = bounded_output(folder_download).await;
    assert!(!output.status.success() && !out.exists(), "{output:?}");
    expect(&[
        (Method::GET, &format!("{artifacts}?name=proof&version=1")),
        (Method::GET, &version),
        (Method::GET, &format!("{version}/member?path=one.txt")),
    ]);

    for (verb, method) in [("block", Method::PUT), ("unblock", Method::DELETE)] {
        let mut blocker = owner();
        blocker
            .env("SHUNT_PROJECT", "lab/ops-7")
            .args(["issue", verb, "lab/default/42", "43"]);
        assert!(bounded_output(blocker).await.status.success());
        expect(&[(
            method,
            "/instances/lab/v1/issues/43/blockers/42?dependent_project=ops-7&prerequisite_project=default",
        )]);
    }

    let mut blocker = owner();
    blocker
        .env("SHUNT_PROJECT", "lab/ops-7")
        .args(["issue", "block", "lab/default/999", "43"]);
    let denied = bounded_output(blocker).await;
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("HTTP 404"));
    expect(&[(
        Method::PUT,
        "/instances/lab/v1/issues/43/blockers/999?dependent_project=ops-7&prerequisite_project=default",
    )]);

    let mut duplicate = owner();
    duplicate.env("SHUNT_PROJECT", "lab/default").args([
        "issue",
        "duplicate",
        "add",
        FOREIGN,
        reference,
    ]);
    assert!(bounded_output(duplicate).await.status.success());
    expect(&[(
        Method::POST,
        &format!("/instances/lab/v1/projects/ops-7/issues/{FOREIGN}/duplicate"),
    )]);

    let mut duplicate = owner();
    duplicate.env("SHUNT_PROJECT", "lab/ops-7").args([
        "issue",
        "duplicate",
        "move",
        "42",
        FOREIGN,
        "lab/ops-7/43",
    ]);
    assert!(bounded_output(duplicate).await.status.success());
    expect(&[(
        Method::POST,
        "/instances/lab/v1/projects/ops-7/issues/42/duplicate",
    )]);

    let mut duplicate = owner();
    duplicate.env("SHUNT_PROJECT", "lab/ops-7").args([
        "issue",
        "duplicate",
        "add",
        "42",
        "lab/default/43",
    ]);
    let denied = bounded_output(duplicate).await;
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("same project"));
    expect(&[]);

    let mut duplicate = owner();
    duplicate.env("SHUNT_PROJECT", "lab/ops-7").args([
        "issue",
        "duplicate",
        "remove",
        ISSUE,
        FOREIGN,
    ]);
    assert!(bounded_output(duplicate).await.status.success());
    expect(&[(
        Method::POST,
        &format!("/instances/lab/v1/projects/ops-7/issues/{ISSUE}/duplicate"),
    )]);

    let run = || {
        let mut command = cli();
        command
            .env("SHUNT_API_KEY", "sk-shr-fixture-only")
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_PROJECT", "ignored")
            .env("SHUNT_AGENT_RUN", ISSUE)
            .env("SHUNT_AGENT_EXECUTION", FOREIGN);
        command
    };
    let mut file_upload = run();
    file_upload
        .args(["artifact", "attach", "lab/ops-7/42", "proof", "--file"])
        .arg(source.join("one.txt"))
        .args(["--base-version", "1", "--request-id", FOREIGN]);
    parse_report(bounded_output(file_upload).await);
    let upload_sha = hex::encode(ring::digest::digest(&ring::digest::SHA256, b"fixture"));
    expect(&[(
        Method::POST,
        &format!(
            "/v1/agents/{ISSUE}/executions/{FOREIGN}/issues/42/artifacts?name=proof&request_id={FOREIGN}&base_version=1&sha256={upload_sha}&kind=file&project=ops-7"
        ),
    )]);
    let actor = format!("run_id={ISSUE}&execution_id={FOREIGN}");
    let mut block = run();
    block.args(["issue", "block", "lab/ops-7/42", "43"]);
    assert!(bounded_output(block).await.status.success());
    expect(&[(
        Method::PUT,
        &format!("/v1/issues/43/blockers/42?prerequisite_project=ops-7&{actor}"),
    )]);
    let mut unblock = run();
    unblock.args(["issue", "unblock", "42", "43"]);
    assert!(bounded_output(unblock).await.status.success());
    expect(&[(
        Method::DELETE,
        &format!("/v1/issues/43/blockers/42?{actor}"),
    )]);

    let mut duplicate = run();
    duplicate.args(["issue", "duplicate", "move", "42", "lab/ops-7/43", FOREIGN]);
    assert!(bounded_output(duplicate).await.status.success());
    expect(&[(
        Method::POST,
        &format!("/v1/projects/auto/issues/42/duplicate?{actor}"),
    )]);

    let mut edit = owner();
    edit.args([
        "issue",
        "edit",
        reference,
        "--task",
        "edited",
        "--base-version",
        "1",
    ]);
    assert!(bounded_output(edit).await.status.success());
    expect(&[(Method::PATCH, "/instances/lab/v1/projects/ops-7/issues/42")]);
    for (args, path) in [
        (
            &["issue", "park", "lab/ops-7/42", "--base-version", "2"][..],
            "park",
        ),
        (
            &["issue", "resume", "42", "--base-version", "2"][..],
            "resume",
        ),
        (
            &[
                "issue",
                "move",
                "42",
                "--state",
                FOREIGN,
                "--base-version",
                "2",
            ][..],
            "move",
        ),
        (
            &["issue", "approve", "42", "--base-version", "2"][..],
            "review",
        ),
        (
            &["issue", "reject", "42", "--base-version", "2"][..],
            "review",
        ),
    ] {
        let mut write = owner();
        write.env("SHUNT_PROJECT", "lab/ops-7").args(args);
        assert!(bounded_output(write).await.status.success());
        expect(&[(
            Method::POST,
            &format!("/instances/lab/v1/projects/ops-7/issues/42/{path}"),
        )]);
    }

    for flag in ["--blocked-by", "--blocks", "--duplicate-of"] {
        let mut create = owner();
        create.args([
            "--project",
            "lab/ops-7",
            "issue",
            "create",
            "--title",
            "fixture",
            flag,
            "lab/default/42",
        ]);
        let result = bounded_output(create).await;
        assert!(!result.status.success() && result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("HTTP 404"));
        expect(&[(Method::POST, "/instances/lab/v1/projects/ops-7/issues")]);
    }

    let mut create = owner();
    create.args([
        "--project",
        "lab/ops-7",
        "issue",
        "create",
        "--title",
        "fixture",
        "--blocked-by",
        FOREIGN,
    ]);
    let result = bounded_output(create).await;
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("HTTP 404"));
    expect(&[(Method::POST, "/instances/lab/v1/projects/ops-7/issues")]);
    let mut create = owner();
    create.args([
        "--project",
        "lab/ops-7",
        "issue",
        "create",
        "--title",
        "single request",
        "--blocked-by",
        "42",
        "--blocks",
        "lab/ops-7/43",
        "--duplicate-of",
        ISSUE,
    ]);
    assert_eq!(
        parse_report(bounded_output(create).await)["issue_id"],
        ISSUE
    );
    expect(&[(Method::POST, "/instances/lab/v1/projects/ops-7/issues")]);

    for selector in [
        "ops / Night Shift",
        "Ops/Night Shift",
        "auto",
        "lab/missing",
    ] {
        let mut list = owner();
        list.args(["--project", selector, "issue", "list", "--json"]);
        let output = bounded_output(list).await;
        assert!(!output.status.success() && output.stdout.is_empty());
        if selector == "lab/missing" {
            assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 404"));
            expect(&[(Method::GET, "/instances/lab/v1/projects/missing/issues")]);
        } else {
            expect(&[]);
        }
    }

    let mut invalid = owner();
    invalid.args(["issue", "show", "Ops / Night Shift/no"]);
    assert_eq!(bounded_output(invalid).await.status.code(), Some(2));
    expect(&[]);

    let mut denied = owner();
    denied
        .env("SHUNT_API_KEY", "sk-shu-denied")
        .args(["issue", "show", reference]);
    let output = bounded_output(denied).await;
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 403"));
    expect(&[(Method::GET, "/instances/lab/v1/projects/ops-7/issues/42")]);

    let mut list_projects = owner();
    list_projects.env("SHUNT_PROJECT", "missing").args([
        "--instance",
        "lab",
        "project",
        "list",
        "--after",
        "default",
    ]);
    assert!(parse_report(bounded_output(list_projects).await)["items"].is_array());
    expect(&[(Method::GET, "/instances/lab/v1/projects?after=default")]);

    let mut create_project = owner();
    create_project.env("SHUNT_PROJECT", "missing").args([
        "project",
        "create",
        "lab/ops-7",
        "--name",
        NAME,
        "--workflow-id",
        ISSUE,
        "--workflow-revision",
        "1",
    ]);
    parse_report(bounded_output(create_project).await);
    expect(&[(Method::POST, "/instances/lab/v1/projects")]);

    for args in [
        &[
            "--instance",
            "lab",
            "--project",
            "ops-7",
            "issue",
            "show",
            "42",
        ][..],
        &[
            "--instance",
            "lab",
            "--project",
            "lab/ops-7",
            "issue",
            "show",
            "42",
        ],
        &["--project", "lab/default", "issue", "show", reference],
        &["issue", "show", "ops-7/42"],
        &["issue", "show", ISSUE],
    ] {
        let mut unsupported = owner();
        unsupported.args(args);
        let output = bounded_output(unsupported).await;
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
        expect(&[]);
    }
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
fn help_omits_configuration_instructions_and_values() {
    let origin = "http://synthetic-user:synthetic-password@127.0.0.1/?key=synthetic-query";
    for (args, expected) in [
        (&["--help"][..], "Show client settings"),
        (&["config", "--help"][..], "type ConfigReport"),
        (
            &["issue", "--help"][..],
            "Create, inspect, and manage issues",
        ),
        (&["context", "--help"][..], "Manage scoped launch context"),
    ] {
        let output = cli()
            .env("SHUNT_SERVER", origin)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8_lossy(&output.stdout);
        assert!(help.contains(expected), "{help}");
        assert!(
            !help.contains("SHUNT_") && !help.contains("--server"),
            "{help}"
        );
        assert_no_marker(&output);
    }
}

#[test]
fn nested_help_describes_operands_without_key_instructions() {
    for (prefix, args, expected) in [
        (
            "shu",
            &["artifact", "attach"][..],
            &[
                "Case-sensitive artifact name",
                "Reuse this ID to retry the same attachment",
            ][..],
        ),
        (
            "shr",
            &["issue", "claim"],
            &["One item from issue queue as JSON", "type Candidate"],
        ),
        (
            "shr",
            &["issue", "handoff"],
            &["Issue version from issue show"],
        ),
        (
            "shu",
            &["project", "archive"],
            &["Archive revision from project show"],
        ),
        (
            "shu",
            &["workflow", "create"],
            &["JSON workflow definition file"],
        ),
        (
            "she",
            &["issue", "watch"],
            &["NDJSON Output", "type IntegrationWatchFrame"],
        ),
        (
            "shn",
            &["execute"],
            &["JSON Input (stdin)", "type ExecutorInput"],
        ),
        (
            "shu",
            &["context", "put"],
            &["Current item revision, or 0 for a new item"],
        ),
        (
            "shu",
            &["journal", "rewrite"],
            &["UTF-8 file containing the replacement journal"],
        ),
        (
            "shu",
            &["instance", "restore"],
            &["New deployment directory"],
        ),
    ] {
        let output = cli()
            .env("SHUNT_API_KEY", format!("sk-{prefix}-help-fixture"))
            .args(args)
            .arg("--help")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        for fragment in expected {
            assert!(help.contains(fragment), "{fragment:?} missing from {help}");
        }
        let prose = help.to_ascii_lowercase();
        for forbidden in [
            "shunt_",
            "owner key",
            "run key",
            "run-key",
            "integration key",
            "runner key",
            "environment variable",
        ] {
            assert!(!prose.contains(forbidden), "{forbidden:?} in {help}");
        }
    }
}

#[test]
fn create_help_respects_credential_modes_and_retires_old_verbs() {
    for (key, extra_visible, hidden_extra) in [
        (
            "sk-shr-synthetic-run",
            &[][..],
            &["--duplicate-of", "--workflow-id"][..],
        ),
        (
            "sk-she-synthetic-integration",
            &["--duplicate-of"][..],
            &["--workflow-id"][..],
        ),
        (
            "sk-shu-synthetic-owner",
            &["--duplicate-of", "--workflow-id"][..],
            &[][..],
        ),
    ] {
        let visible = ["--blocks", "--blocked-by"]
            .into_iter()
            .chain(extra_visible.iter().copied())
            .collect::<Vec<_>>();
        let hidden = [
            "--parent",
            "--blocks-parent",
            "--base-version",
            "--workflow-revision",
            "--requested-state",
        ]
        .into_iter()
        .chain(hidden_extra.iter().copied())
        .collect::<Vec<_>>();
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
        ("issue", &["activate", "workflow"][..]),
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
            ["--run", "Show the run and its ordered logs"],
        ),
        (
            "actions",
            "Show available workflow actions.",
            ["issue transition", "--evidence-version once per gate"],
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
    for key in [owner, run, integration] {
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
        (owner, "actions", "Use issue transition"),
        (run, "actions", "type ClaimWorkflow ="),
        (
            integration,
            "actions",
            "authorized by the current entry or an available action.",
        ),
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
        (integration, "actions", "QualifiedActorWorkflow", true),
        (run, "actions", "ClaimWorkflow", false),
        (integration, "transition", "WorkflowView", false),
        (owner, "transition", "WorkflowView", false),
    ] {
        let page = render(key, verb);
        let extra: &[&str] = if key == integration && verb == "actions" {
            assert!(page.contains("pull_requests?:"), "{page}");
            &["PullRequestEvidence"]
        } else {
            assert!(!page.contains("pull_requests"), "{page}");
            &[]
        };
        assert_workflow_declarations(&page, root, extra);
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
    for (key, verb) in [(owner, "actions"), (run, "actions"), (run, "transition")] {
        assert!(render(key, verb).contains("project/number, or bare number in scope"));
    }
    assert!(render(integration, "actions").contains("project/number, or number with --project."));
    assert!(
        render(integration, "transition").contains("project/number, or number with --project.")
    );
    for key in [owner, run, integration] {
        assert!(render(key, "transition").contains("<ISSUE> <ACTION>"));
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
        (Some("sk-she-synthetic-integration"), "issue", "member"),
        (Some("sk-shn-synthetic-runner"), "runner", "agent"),
        (Some("sk-shr-synthetic-run"), "issue", "workflow"),
        (Some("synthetic-unknown"), "runner", ""),
    ] {
        let page = help(bounded_output(render(key, &["--help"])).await);
        let entry = |name| {
            page.lines()
                .any(|line| line.split_whitespace().next() == Some(name))
        };
        assert!(entry(visible), "{visible} missing from help:\n{page}");
        assert!(!entry("execute"));
        if !hidden.is_empty() {
            assert!(!entry(hidden), "{hidden} unexpectedly visible:\n{page}");
        }
        if key.is_some_and(|key| key.starts_with("sk-she-")) {
            for name in ["workflow", "routing", "agent", "usage"] {
                assert!(entry(name), "{name} missing from integration help:\n{page}");
            }
        }
        if key.is_some_and(|key| key.starts_with("sk-shr-")) {
            assert!(entry("artifact"));
            assert!(!entry("routing"));
        }
        if key.is_some_and(|key| key.starts_with("sk-shu-")) {
            assert!(entry("runner"));
        }
        if key.is_some_and(|key| key.starts_with("sk-shn-")) {
            for name in ["issue", "workflow", "routing", "agent", "run", "serve"] {
                assert!(!entry(name));
            }
            assert!(!entry("backup") && entry("config"));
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
        assert!(!entry("activate"));
        assert!(entry("transition"));
        assert!(entry("watch"));
    }
    for (key, issue, diagnostic) in [
        (integration, "1", "select a project as instance/project"),
        (run, "default/1", "configure SHUNT_AGENT_RUN"),
    ] {
        let result = bounded_output(render(key, &["issue", "actions", issue])).await;
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains(diagnostic));
        assert_no_marker(&result);
    }
    for mode in ["--help", "-h"] {
        for (key, owner) in [(run, false), (Some("sk-shu-synthetic-owner"), true)] {
            let page = help(bounded_output(render(key, &["artifact", mode])).await);
            let listed = |name| {
                page.lines()
                    .any(|line| line.split_whitespace().next() == Some(name))
            };
            assert!(listed("attach"));
            assert!(!listed("upload"));
            assert!(!listed("download") && !listed("folder"));
            for verb in ["list", "show", "get", "current", "reaffirm"] {
                assert_eq!(listed(verb), owner, "{verb}: {page}");
            }
        }
    }
    for (key, folders) in [(run, false), (owner, true)] {
        let attach = help(bounded_output(render(key, &["artifact", "attach", "--help"])).await);
        assert!(attach.contains("Attach a new artifact version"));
        assert!(attach.contains("type Receipt ="));
        for source in ["--file", "--text", "--link", "--pull-request"] {
            assert!(attach.contains(source), "{attach}");
        }
        assert_eq!(attach.contains("--folder"), folders, "{attach}");
    }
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
    let workflow = help(bounded_output(render(owner, &["help", "workflow"])).await);
    let entry = |name| {
        workflow
            .lines()
            .any(|line| line.split_whitespace().next() == Some(name))
    };
    assert!(
        ["list", "show", "create", "edit", "retire"]
            .into_iter()
            .all(entry)
    );
    assert!(
        !["definition", "watch", "inspect", "take"]
            .into_iter()
            .any(entry)
    );
    let list = help(bounded_output(render(owner, &["workflow", "list", "--help"])).await);
    assert!(list.contains("type WorkflowPage =") && list.contains("type WorkflowSummary ="));
    let owner_watch = help(bounded_output(render(owner, &["issue", "watch", "--help"])).await);
    assert!(owner_watch.contains("Only issue frames are emitted"));
    assert!(!owner_watch.contains("--queue"));
    let run_watch = help(bounded_output(render(run, &["issue", "watch", "--help"])).await);
    assert!(!run_watch.contains("--queue"));
    for args in [
        &["issue", "watch", "--help"][..],
        &["issue", "watch", "--queue", "--help"][..],
        &["issue", "watch", "--changes", "--help"][..],
    ] {
        let watch = help(bounded_output(render(integration, args)).await);
        for text in [
            "NDJSON Output",
            "Each stdout line is one frame.",
            "Select a project for --queue",
            "type IntegrationWatchFrame =",
            "type ChangesWatchFrame =",
            "issue: QualifiedActorIssue",
            "issues: Array<QualifiedActorIssue>",
            "events: Array<QualifiedActorEvent>",
            "through: string",
        ] {
            assert!(watch.contains(text), "{text} in {watch}");
        }
        for hidden in [
            "--state",
            "--kind",
            "--since",
            "--until",
            "--history-through",
            "sequence:",
            "high_water:",
            "grant_id",
            "route_decision",
        ] {
            assert!(!watch.contains(hidden), "{hidden} in {watch}");
        }
    }
    let short = help(bounded_output(render(integration, &["issue", "watch", "-h"])).await);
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
                    "transition" =>
                        key == run || key == owner || key == integration || key.is_none(),
                    _ => key == run,
                },
                "{page}"
            );
        }
    }
    for key in [owner, run] {
        let create = help(bounded_output(render(key, &["issue", "create", "--help"])).await);
        assert!(
            create.contains("--title <TITLE>") && create.contains("--description <DESCRIPTION>")
        );
        assert!(!create.contains("--task"));
    }
    let show = help(bounded_output(render(owner, &["help", "issue", "show"])).await);
    assert!(show.contains("--run"));
    for key in [run, owner] {
        for verb in ["block", "unblock"] {
            let page = help(bounded_output(render(key, &["issue", verb, "--help"])).await);
            for flag in ["--run-id", "--execution-id", "--claim-id"] {
                assert!(!page.contains(flag), "{page}");
            }
        }
    }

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
        (owner, false, &["--parent", id][..], "unexpected argument"),
        (run, false, &[][..], "configure SHUNT_AGENT_RUN"),
        (owner, true, &[][..], "requires a run key"),
        (
            run,
            true,
            &["--base-version", "1"][..],
            "unexpected argument",
        ),
        (
            run,
            true,
            &["--requested-state", id][..],
            "unexpected argument",
        ),
        (run, true, &["--blocks-parent"][..], "unexpected argument"),
        (run, true, &["--duplicate-of", id][..], "does not accept"),
        (
            run,
            true,
            &["--workflow-id", id][..],
            "does not accept --workflow-id",
        ),
        (
            integration,
            false,
            &["--workflow-id", id][..],
            "does not accept --workflow-id",
        ),
    ] {
        let mut args = vec!["issue", "create", "--title", "fixture"];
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
            "--title",
            "fixture",
        ],
    );
    project_override
        .env("SHUNT_AGENT_RUN", id)
        .env("SHUNT_AGENT_EXECUTION", id);
    let output = bounded_output(project_override).await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not accept --project"));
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
        &["--project", "default", "issue", "comments", id],
    ))
    .await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("project reference as instance/project")
    );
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
            &["runner", "config"],
            &["agent", "run", "issue", "workflow", "serve", "backup"],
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
            "sk-she-synthetic-integration",
            &["issue"],
            &[
                "comment",
                "comments",
                "comment-history",
                "label",
                "show",
                "list",
            ],
            &["comment-edit"],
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
            format!("/instances/lab/v1/projects/ops/issues/{id}"),
        ),
        (
            "sk-she-synthetic-integration.*",
            &["issue", "actions", id],
            format!("/instances/lab/v1/integration/projects/ops/issues/{id}/workflow"),
        ),
        (
            "sk-shn-synthetic-runner!?",
            &["runner", "--enable-agent", "lab/ops", "--", "/bin/true"],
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
            .env("SHUNT_PROJECT", "lab/ops")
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
fn agent_list_help_separates_owned_and_shared_json() {
    let help = |key: Option<&str>, args: &[&str]| {
        let mut command = cli();
        if let Some(key) = key {
            command.env("SHUNT_API_KEY", key);
        }
        let output = command.args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let owner = Some("sk-shu-synthetic-owner");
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

    let integration = Some("sk-she-synthetic-integration");
    let shared = help(integration, &["agent", "list", "--help"]);
    for fragment in [
        "JSON Output",
        "type SharedRunPage =",
        "type SharedRun =",
        "next_cursor:",
        "registered_at:",
    ] {
        assert!(
            shared.contains(fragment),
            "{fragment:?} missing from {shared}"
        );
    }
    for private in [
        "type ActiveAgentRun",
        "runner:",
        "runner_name:",
        "launch_context:",
        "logs:",
        "receipt:",
        "usage:",
        "stop_pending",
    ] {
        assert!(!shared.contains(private), "{private:?} leaked in {shared}");
    }
    assert!(!help(integration, &["agent", "list", "-h"]).contains("JSON Output"));
    for key in [
        None,
        Some("sk-shr-synthetic-run"),
        Some("sk-shn-synthetic-runner"),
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
        controls.contains("Show runner pickup and any active cooldown"),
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
    assert!(
        controls.contains("Register the runner and save its key locally"),
        "{controls}"
    );
    let register = help(owner, &["runner", "register", "--help"]);
    assert!(
        register.contains("type Registered =") && register.contains("--key-file"),
        "{register}"
    );
    assert!(!help(runner, &["runner", "register", "--help"]).contains("JSON Output"));
    assert!(!controls.contains("--enable-agent"), "{controls}");
    assert!(!controls.contains("--config"), "{controls}");
    let daemon = help(runner, &["runner", "--help"]);
    assert!(daemon.contains("--enable-agent"), "{daemon}");
    assert!(daemon.contains("Trusted local harness command"), "{daemon}");
    assert!(daemon.contains("--config") && !daemon.contains("--declaration"));
    assert!(!daemon.contains("Pause new work"), "{daemon}");
    assert!(!daemon.contains("Register the runner"), "{daemon}");
    assert!(!daemon.contains("Read private activity"), "{daemon}");
    let activity = help(owner, &["runner", "activity", "--help"]);
    assert!(
        activity.contains("next_cursor") && activity.contains("--after"),
        "{activity}"
    );
    for verb in ["show", "pause", "resume"] {
        let command = help(owner, &["runner", verb, "--help"]);
        if verb == "show" {
            assert!(command.contains("type PickupStatus ="), "{command}");
            assert!(
                command.contains("backoff_until: number | null"),
                "{command}"
            );
        } else {
            assert!(command.contains("type Pickup ="), "{command}");
            assert!(!command.contains("backoff_until"), "{command}");
        }
        assert!(command.contains("revision: number"), "{command}");
        assert!(!help(runner, &["runner", verb, "--help"]).contains("JSON Output"));
    }
}

#[test]
fn runner_cli_rejects_legacy_or_missing_scope_before_network() {
    let command = |args: &[&str]| {
        cli()
            .env_remove("SHUNT_SERVER")
            .env("SHUNT_API_KEY", "sk-shn-synthetic-runner")
            .arg("runner")
            .args(args)
            .output()
            .unwrap()
    };
    let exact = command(&[
        "--enable-agent",
        "work/default/00000000-0000-0000-0000-000000000061/00000000-0000-0000-0000-000000000064",
        "--",
        "/bin/true",
    ]);
    assert!(!exact.status.success());
    assert!(String::from_utf8_lossy(&exact.stderr).contains("INSTANCE_ID"));
    let omitted = command(&["--", "/bin/true"]);
    assert!(!omitted.status.success());
    assert!(String::from_utf8_lossy(&omitted.stderr).contains("--enable-agent"));
    let legacy = command(&["--declaration", "unused.json", "--", "/bin/true"]);
    assert!(!legacy.status.success());
    assert!(
        String::from_utf8_lossy(&legacy.stderr).contains("unexpected argument '--declaration'")
    );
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
                "type ExecutorInput",
                "run_id: string",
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
    let executor_help = render(&["execute"], "--help");
    assert!(!executor_help.contains("JSON Output"));
    assert!(!executor_help.contains("run_key"));
}

#[test]
fn execute_requires_a_run_key_and_rejects_keys_in_stdin() {
    use std::process::Stdio;

    let input = json!({
        "run_id": "5dfad185-68e4-4a37-9ded-f2996f309838",
        "model": "local-command",
        "effort": "fixed",
        "run_key": "sk-shr-synthetic-stdin-secret",
    });
    for (key, input, error) in [
        (None, &input, "configure SHUNT_API_KEY"),
        (
            Some("sk-shn-synthetic-runner-secret"),
            &input,
            "must be a run key",
        ),
        (
            Some("sk-shr-synthetic-env-secret"),
            &input,
            "invalid executor input",
        ),
        (
            Some("sk-shr-synthetic-env-secret"),
            &json!("sk-shr-synthetic-stdin-secret"),
            "invalid executor input",
        ),
    ] {
        let mut command = cli();
        command
            .args(["execute", "--", "/bin/false"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(key) = key {
            command.env("SHUNT_API_KEY", key);
        }
        let mut child = command.spawn().unwrap();
        // Missing/wrong kind exits before it needs to consume the input.
        let sent = serde_json::to_writer(child.stdin.take().unwrap(), input);
        if key.is_some_and(|key| key.starts_with("sk-shr-")) {
            sent.unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "must not write an execution ID");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(error), "{stderr}");
        assert!(!stderr.contains("synthetic-"), "{stderr}");
    }
}

#[tokio::test]
async fn artifact_show_validates_every_manifest_and_caps_current_metadata() {
    const ISSUE: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    const ID: &str = "5dfad185-68e4-4a37-9ded-f2996f309839";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(|uri: Uri| async move {
            let mut folder = json!({"version_id":ID,"version":1,"issue_version":2,"kind":"folder","content_type":null});
            let mut current = json!({"version_id":ID,"version":2,"issue_version":3,"kind":"file","content_type":null});
            let entry = json!({"path":"report.txt","bytes":1,"sha256":"0".repeat(64)});
            let mut history = json!([]);
            match uri.query().unwrap_or("") {
                "name=missing" => current = folder,
                "name=unexpected" => current["manifest"] = json!([entry]),
                "name=null" => current["manifest"] = json!(null),
                "name=bad-history" => {
                    let mut invalid = entry;
                    invalid["path"] = json!("../escape");
                    folder["manifest"] = json!([invalid]);
                    history = json!([folder]);
                }
                "name=oversized" => return Json(json!({"padding":"x".repeat(9000)})),
                _ => {
                    folder["manifest"] = json!([entry]);
                    history = json!([folder]);
                }
            }
            Json(json!({"name":"proof","current":current,"history":history,"next_before":null}))
        });
        axum::serve(listener, app).await.unwrap();
    });
    let owner = || {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_PROJECT", "lab/ops")
            .env("SHUNT_API_KEY", "sk-shu-synthetic-owner");
        command
    };
    for (name, error) in [
        ("missing", "missing folder manifest"),
        ("unexpected", "unexpected manifest"),
        ("null", "invalid artifact history response"),
        ("bad-history", "invalid folder member path"),
    ] {
        for format in [None, Some("--json")] {
            let mut command = owner();
            command.args(["artifact", "show", ISSUE, name]).args(format);
            let output = bounded_output(command).await;
            assert!(
                !output.status.success() && output.stdout.is_empty(),
                "{output:?}"
            );
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(error),
                "{output:?}"
            );
        }
    }
    let mut command = owner();
    command.args(["artifact", "show", ISSUE, "proof", "--json"]);
    let response = parse_report(bounded_output(command).await);
    assert_eq!(response["history"][0]["manifest"][0]["path"], "report.txt");
    let mut command = owner();
    command.args(["artifact", "current", ISSUE, "oversized"]);
    let output = bounded_output(command).await;
    assert!(
        !output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("exceeds 8192 bytes"));
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_controls_use_the_given_id_in_one_request() {
    const ID: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let listener_task = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, payload: axum::body::Bytes| {
                let tx = tx.clone();
                async move {
                    let body = (!payload.is_empty())
                        .then(|| serde_json::from_slice::<Value>(&payload).unwrap());
                    tx.send((method, uri.to_string(), body)).unwrap();
                    Json(json!({}))
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    let path = format!("/v1/runners/{ID}/pickup");
    let key_endpoint = format!("/v1/runners/{ID}/key");
    let dir = tempfile::tempdir().unwrap();
    let key_file = dir.path().join("replacement.key");
    let replacement = format!("sk-shn-{}", "19".repeat(32));
    std::fs::write(&key_file, &replacement).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let key_file = key_file.to_str().unwrap();
    for (args, expected_method, expected_path, expected_body) in [
        (
            vec![
                "rotate-key",
                ID,
                "--generation",
                "1",
                "--key-file",
                key_file,
            ],
            Method::PUT,
            key_endpoint.as_str(),
            Some(json!({"generation":1,"bearer":replacement})),
        ),
        (
            vec!["revoke-key", ID, "--generation", "2"],
            Method::DELETE,
            key_endpoint.as_str(),
            Some(json!({"generation":2})),
        ),
        (vec!["list"], Method::GET, "/v1/runners", None),
        (vec!["activity"], Method::GET, "/v1/runners/activity", None),
        (
            vec!["activity", "--after", "saved-cursor"],
            Method::GET,
            "/v1/runners/activity?after=saved-cursor",
            None,
        ),
        (vec!["show", ID], Method::GET, path.as_str(), None),
        (
            vec!["pause", ID, "--base-revision", "1"],
            Method::PUT,
            path.as_str(),
            Some(json!({"base_revision":1,"paused":true})),
        ),
        (
            vec!["resume", ID, "--base-revision", "2"],
            Method::PUT,
            path.as_str(),
            Some(json!({"base_revision":2,"paused":false})),
        ),
    ] {
        let origin = origin.clone();
        let args: Vec<_> = args.into_iter().map(str::to_owned).collect();
        tokio::task::spawn_blocking(move || {
            report(
                cli()
                    .env("SHUNT_API_KEY", "sk-shu-fixture")
                    .env("SHUNT_SERVER", origin)
                    .arg("runner")
                    .args(args),
            )
        })
        .await
        .unwrap();
        assert_eq!(
            seen.try_recv().unwrap(),
            (expected_method, expected_path.to_owned(), expected_body)
        );
        assert!(seen.try_recv().is_err(), "unexpected runner lookup");
    }
    listener_task.abort();
}

#[tokio::test]
async fn membership_and_consent_invoke_one_operation_without_a_lookup() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri| {
            let sent = sent.clone();
            async move {
                sent.send((method, uri)).unwrap();
                Json(json!({}))
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let fingerprint = "ab".repeat(32);
    for (args, method, path) in [
        (
            vec!["--instance", "lab", "member", "list"],
            Method::GET,
            "/instances/lab/v1/members",
        ),
        (
            vec![
                "--instance",
                "lab",
                "member",
                "grant",
                "alice",
                "--fingerprint",
                fingerprint.as_str(),
            ],
            Method::POST,
            "/instances/lab/v1/members",
        ),
        (
            vec!["--instance", "lab", "member", "revoke", "alice"],
            Method::POST,
            "/instances/lab/v1/members/alice/revoke",
        ),
        (
            vec!["issue", "consent", "lab/ops/42"],
            Method::GET,
            "/instances/lab/v1/projects/ops/issues/42/runner-consent",
        ),
        (
            vec![
                "issue",
                "consent",
                "lab/ops/42",
                "--deny",
                "--base-version",
                "4",
            ],
            Method::PUT,
            "/instances/lab/v1/projects/ops/issues/42/runner-consent",
        ),
    ] {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", "sk-shu-test")
            .args(args);
        let output = bounded_output(command).await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let (actual_method, uri) = received.try_recv().unwrap();
        assert_eq!((actual_method, uri.path()), (method, path));
        assert!(received.try_recv().is_err(), "unexpected lookup");
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn member_key_changes_send_the_fingerprint_in_one_request() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, payload: axum::body::Bytes| {
                let sent = sent.clone();
                async move {
                    let body = (!payload.is_empty())
                        .then(|| serde_json::from_slice::<Value>(&payload).unwrap());
                    sent.send((method, uri.to_string(), body)).unwrap();
                    Json(json!({}))
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("member.key");
    let proof = report(cli().args(["member", "key", "--key-file"]).arg(&path));
    let key_file = path.to_str().unwrap();
    for (args, method, path, body) in [
        (vec!["list"], Method::GET, "/v1/member-keys", None),
        (
            vec!["add", "laptop", "--key-file", key_file],
            Method::POST,
            "/v1/member-keys/laptop",
            Some(proof.clone()),
        ),
        (
            vec![
                "rotate",
                "laptop",
                "--generation",
                "1",
                "--key-file",
                key_file,
            ],
            Method::PUT,
            "/v1/member-keys/laptop",
            Some(json!({"generation":1,"fingerprint":proof["fingerprint"]})),
        ),
        (
            vec!["revoke", "laptop", "--generation", "2"],
            Method::DELETE,
            "/v1/member-keys/laptop",
            Some(json!({"generation":2})),
        ),
    ] {
        let origin = origin.clone();
        let args: Vec<_> = args.into_iter().map(str::to_owned).collect();
        tokio::task::spawn_blocking(move || {
            report(
                cli()
                    .env("SHUNT_API_KEY", "sk-shu-fixture")
                    .env("SHUNT_SERVER", origin)
                    .args(["member", "keys"])
                    .args(args),
            )
        })
        .await
        .unwrap();
        assert_eq!(seen.try_recv().unwrap(), (method, path.to_owned(), body));
        assert!(seen.try_recv().is_err());
    }
    server.abort();
}

#[tokio::test]
async fn scoped_proposal_review_uses_one_request() {
    const KEY: &str = "sk-she-fixture-only";
    const ISSUE: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, Json(body): Json<Value>| {
                let sent = sent.clone();
                async move {
                    sent.send((
                        method,
                        uri.to_string(),
                        headers["authorization"].clone(),
                        body,
                    ))
                    .unwrap();
                    StatusCode::NO_CONTENT
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    for (decision, reference, issue, explicit, fallback) in [
        ("approve", ISSUE, ISSUE, true, Some("other")),
        ("reject", "lab/ops/42", "42", false, Some("other")),
        ("approve", "42", "42", false, Some("lab/ops")),
    ] {
        let mut command = cli();
        command
            .env("SHUNT_API_KEY", KEY)
            .env("SHUNT_SERVER", &origin);
        if explicit {
            command.args(["--project", "lab/ops"]);
        }
        if let Some(project) = fallback {
            command.env("SHUNT_PROJECT", project);
        }
        command.args(["issue", decision, reference, "--base-version", "2"]);
        let output = bounded_output(command).await;
        assert!(
            output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
        let (method, path, authorization, body) = seen.try_recv().unwrap();
        assert_eq!(method, Method::POST);
        assert_eq!(
            path,
            format!("/instances/lab/v1/projects/ops/issues/{issue}/review")
        );
        assert_eq!(authorization, format!("Bearer {KEY}"));
        assert_eq!(body, json!({"decision":decision,"base_version":2}));
        assert!(seen.try_recv().is_err());
    }
    let mut missing_project = cli();
    missing_project
        .env("SHUNT_API_KEY", KEY)
        .env("SHUNT_SERVER", &origin)
        .env_remove("SHUNT_PROJECT")
        .args(["issue", "approve", ISSUE, "--base-version", "2"]);
    let output = bounded_output(missing_project).await;
    assert!(!output.status.success());
    assert!(seen.try_recv().is_err());
    server.abort();
}

#[tokio::test]
async fn named_integration_controls_use_one_actor_qualified_request() {
    use std::os::unix::fs::PermissionsExt as _;

    const ACTOR: &str = "ci_release-2";
    const OWNER: &str = "sk-shu-fixture";
    const ID: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    const STATE: &str = "a0a796bf-19d7-4275-bda4-603ba52abec6";
    const CREDENTIAL: &str = "da12ed81-75a4-4c54-a620-b7bb8c9dbaef";
    const BINDING: &str = "06a301be-af70-46dd-827f-c310c6cf5044";
    const GRANT: &str = "c5edb15d-4d40-4252-a945-fe64a4ebf971";

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let fixture_bearer = format!("sk-she-{}", "ac".repeat(32));
    let reply_bearer = fixture_bearer.clone();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, bytes: axum::body::Bytes| {
                let sent = sent.clone();
                let bearer = reply_bearer.clone();
                async move {
                    let path = uri.path().to_owned();
                    let body = (!bytes.is_empty()).then(|| serde_json::from_slice::<Value>(&bytes).unwrap());
                    assert_eq!(headers["authorization"], format!("Bearer {OWNER}"));
                    let reply = if path.ends_with("/key") {
                        let mut view = json!({
                            "integration_id":ID,
                            "credential_id":CREDENTIAL,
                            "version":format!("key-v1.{STATE}.2.{CREDENTIAL}"),
                        });
                        if body.as_ref().is_some_and(|b| matches!(b["operation"].as_str(), Some("register" | "rotate"))) {
                            view["bearer"] = json!(bearer);
                        }
                        view
                    } else {
                        json!({"scope":"none","project_ids":[],"capabilities":[],"version":format!("v1.{BINDING}.0.-")})
                    };
                    sent.send((method, path, body)).unwrap();
                    Json(reply)
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let file = |name| dir.path().join(name).to_str().unwrap().to_owned();
    let first = file("first.key");
    let reissued = file("reissued.key");
    let rotated = file("rotated.key");
    let rejected = file("invalid.key");
    let invalid = "a".repeat(65);
    let run = |args: &[&str]| {
        let mut command = cli();
        command
            .env("SHUNT_API_KEY", OWNER)
            .env("SHUNT_SERVER", &origin)
            .args(["--instance", "lab", "integration"])
            .args(args);
        command
    };

    for actor in [
        "", "CI", "ci/ops", "ci%2fops", "ci?ops", "ci#ops", "ci ops", &invalid,
    ] {
        let output = bounded_output(run(&["key", "register", actor, "--key-out", &rejected])).await;
        assert_eq!(output.status.code(), Some(2), "{actor:?}: {output:?}");
        assert!(!std::path::Path::new(&rejected).exists());
        let output = bounded_output(run(&["grant", "show", actor])).await;
        assert_eq!(output.status.code(), Some(2), "{actor:?}: {output:?}");
        assert!(seen.try_recv().is_err(), "invalid actor reached the server");
    }
    let output = bounded_output(run(&[
        "key",
        "register",
        ACTOR,
        "--base-version",
        "not-a-key-version",
        "--key-out",
        &rejected,
    ]))
    .await;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(!std::path::Path::new(&rejected).exists());
    assert!(
        seen.try_recv().is_err(),
        "invalid base version reached server"
    );

    for group in ["key", "grant"] {
        let view = parse_report(bounded_output(run(&[group, "show", ACTOR])).await);
        assert!(view.get("bearer").is_none());
        let path = format!("/instances/lab/v1/integrations/{ACTOR}/{group}");
        assert_eq!(seen.try_recv().unwrap(), (Method::GET, path, None));
        assert!(seen.try_recv().is_err(), "show made an extra request");
    }

    let key_path = format!("/instances/lab/v1/integrations/{ACTOR}/key");
    for (operation, destination, base) in [
        ("register", Some(&first), None),
        ("register", Some(&reissued), Some(("1", "none"))),
        ("rotate", Some(&rotated), Some(("2", CREDENTIAL))),
        ("revoke", None, Some(("2", CREDENTIAL))),
    ] {
        let mut args = vec!["key", operation, ACTOR];
        if let Some(file) = destination {
            args.extend(["--key-out", file]);
        }
        let expected = base.map(|(generation, credential)| {
            let credential = if credential == "none" {
                "-"
            } else {
                credential
            };
            format!("key-v1.{STATE}.{generation}.{credential}")
        });
        if let Some(version) = &expected {
            args.extend(["--base-version", version]);
        }
        let view = parse_report(bounded_output(run(&args)).await);
        assert!(view.get("bearer").is_none());
        assert_eq!(
            seen.try_recv().unwrap(),
            (
                Method::PUT,
                key_path.clone(),
                Some(json!({"operation":operation,"expected":expected}))
            )
        );
        assert!(
            seen.try_recv().is_err(),
            "{operation} made an extra request"
        );
        if let Some(file) = destination {
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::read_to_string(file).unwrap(),
                format!("{fixture_bearer}\n")
            );
        }
    }

    let grant_path = format!("/instances/lab/v1/integrations/{ACTOR}/grant");
    let initial = format!("v1.{BINDING}.0.-");
    let current = format!("v1.{BINDING}.1.{GRANT}");
    for (verb, flags, grant, version) in [
        (
            "set",
            &[
                "ops",
                "ship",
                "--capability",
                "review-proposals",
                "--capability",
                "manage-journals",
                "--capability",
                "review-proposals",
            ][..],
            json!({"scope":"selected","project_ids":["ops","ship"],"capabilities":["manage-journals","review-proposals"]}),
            initial.as_str(),
        ),
        (
            "set",
            &["--all"][..],
            json!({"scope":"all","capabilities":[]}),
            current.as_str(),
        ),
        (
            "revoke",
            &[][..],
            json!({"scope":"revoked"}),
            current.as_str(),
        ),
    ] {
        let mut args = vec!["grant", verb, ACTOR];
        args.extend(flags);
        args.extend(["--base-version", version]);
        parse_report(bounded_output(run(&args)).await);
        assert_eq!(
            seen.try_recv().unwrap(),
            (
                Method::PUT,
                grant_path.clone(),
                Some(json!({"expected":version,"grant":grant}))
            )
        );
        assert!(seen.try_recv().is_err(), "{verb} made an extra request");
    }

    for args in [
        &[
            "grant",
            "set",
            ACTOR,
            "--all",
            "--base-version",
            &initial,
            "--capability",
            "unknown",
        ][..],
        &["grant", "revoke", ACTOR, "--base-version", "invalid"][..],
        &[
            "grant",
            "set",
            ACTOR,
            "--all",
            "--base-version",
            &current,
            "--edit-journal",
        ][..],
    ] {
        let output = bounded_output(run(args)).await;
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(
            seen.try_recv().is_err(),
            "invalid command reached the server"
        );
    }

    let output = bounded_output(run(&["key", "register", ACTOR, "--key-out", &first])).await;
    assert!(
        !output.status.success(),
        "registration overwrote an existing key"
    );
    assert_eq!(
        std::fs::read_to_string(&first).unwrap(),
        format!("{fixture_bearer}\n")
    );
    assert!(
        seen.try_recv().is_err(),
        "existing key file did not prevent the request"
    );
    server.abort();
}

#[tokio::test]
async fn run_journal_show_reads_only_its_live_journal_in_one_request() {
    const KEY: &str = "sk-shr-synthetic-journal";
    const RUN: &str = "a0a796bf-19d7-4275-bda4-603ba52abec6";
    const EXECUTION: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let journal = json!({"project_id":"ops","state_id":EXECUTION,"version":3,"activity_sequence":42,"body":"latest"});
    let response = journal.clone();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let sent = sent.clone();
            let response = response.clone();
            async move {
                sent.send((method, uri.to_string(), headers["authorization"].clone()))
                    .unwrap();
                Json(response)
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let run = |args: &[&str]| {
        let mut cmd = cli();
        cmd.env("SHUNT_API_KEY", KEY)
            .env("SHUNT_AGENT_RUN", RUN)
            .env("SHUNT_AGENT_EXECUTION", EXECUTION)
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_PROJECT", "other/project")
            .env("SHUNT_INSTANCE", "other")
            .args(args);
        cmd
    };
    assert_eq!(
        parse_report(bounded_output(run(&["journal", "show"])).await),
        journal
    );
    let (method, path, bearer) = seen.try_recv().unwrap();
    assert_eq!(method, Method::GET);
    assert_eq!(
        path,
        format!("/v1/agents/{RUN}/journal?execution_id={EXECUTION}")
    );
    assert_eq!(bearer, format!("Bearer {KEY}"));
    assert!(seen.try_recv().is_err(), "unexpected additional request");

    for args in [
        &["--project", "other/project", "journal", "show"][..],
        &["journal", "show", "--instance", "other"],
        &["journal", "show", "--state", EXECUTION],
        &["journal", "show", "--version", "1"],
        &["journal", "history", "--state", EXECUTION],
        &[
            "journal",
            "append",
            "--state",
            EXECUTION,
            "--request-id",
            RUN,
            "--file",
            "-",
        ],
        &[
            "journal",
            "rewrite",
            "--state",
            EXECUTION,
            "--request-id",
            RUN,
            "--file",
            "-",
            "--base-version",
            "0",
        ],
    ] {
        let result = bounded_output(run(args)).await;
        assert!(
            !result.status.success() && result.stdout.is_empty(),
            "{args:?}"
        );
        assert!(seen.try_recv().is_err(), "{args:?} reached the server");
    }
    for name in ["SHUNT_AGENT_RUN", "SHUNT_AGENT_EXECUTION"] {
        for value in [None, Some("not-a-uuid")] {
            let mut cmd = run(&["journal", "show"]);
            if let Some(value) = value {
                cmd.env(name, value);
            } else {
                cmd.env_remove(name);
            }
            let result = bounded_output(cmd).await;
            assert!(!result.status.success() && result.stdout.is_empty());
            assert!(String::from_utf8_lossy(&result.stderr).contains(name));
            assert!(seen.try_recv().is_err());
        }
    }
    server.abort();
}

#[test]
fn journal_help_matches_credentials() {
    let help = |key: &str, args: &[&str]| {
        let output = cli().env("SHUNT_API_KEY", key).args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let lists = |text: &str, verb| {
        text.lines()
            .any(|line| line.split_whitespace().next() == Some(verb))
    };
    let run = "sk-shr-synthetic-journal";
    assert!(lists(&help(run, &["--help"]), "journal"));
    assert!(!lists(
        &help("sk-shn-synthetic-runner", &["--help"]),
        "journal"
    ));
    for (key, managed) in [
        (run, false),
        ("sk-shu-owner", true),
        ("sk-she-integration", true),
    ] {
        let group = help(key, &["journal", "--help"]);
        assert!(lists(&group, "show"));
        for verb in ["history", "append", "rewrite"] {
            assert_eq!(lists(&group, verb), managed);
        }
        let show = help(key, &["journal", "show", "--help"]);
        assert!(show.contains("type LiveJournal ="));
        for selector in ["--state", "--version", "JournalVersionRecord"] {
            assert_eq!(show.contains(selector), managed, "{show}");
        }
    }
}

#[tokio::test]
async fn scoped_journal_commands_use_exactly_one_project_state_request() {
    const OWNER: &str = "sk-shu-fixture-only";
    const STATE: &str = "a0a796bf-19d7-4275-bda4-603ba52abec6";
    const ID: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, bytes: axum::body::Bytes| {
                let sent = sent.clone();
                async move {
                    assert_eq!(headers["authorization"], format!("Bearer {OWNER}"));
                    let body = (!bytes.is_empty())
                        .then(|| serde_json::from_slice::<Value>(&bytes).unwrap());
                    sent.send((method, uri.to_string(), body)).unwrap();
                    Json(json!({"ok":true}))
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    let entry = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(entry.path(), "journal text").unwrap();
    let file = entry.path().to_str().unwrap();
    let run = |project: Option<&str>, args: &[&str]| {
        let mut command = cli();
        command
            .env("SHUNT_API_KEY", OWNER)
            .env("SHUNT_SERVER", &origin);
        if let Some(project) = project {
            command
                .env("SHUNT_PROJECT", "ignored-by-flag")
                .args(["--project", project]);
        }
        command
            .args(["journal", args[0], "--state", STATE])
            .args(&args[1..]);
        command
    };
    let path = |project| format!("/instances/lab/v1/projects/{project}/states/{STATE}/journal");
    let explicit = path("ops");
    let from_env = path("from-env");
    let calls: &[(&[&str], Method, &str, Option<Value>)] = &[
        (&["show"], Method::GET, &from_env, None),
        (
            &["show", "--version", "2"],
            Method::GET,
            &format!("{explicit}?version=2"),
            None,
        ),
        (
            &["history", "--cursor", "some:cursor"],
            Method::GET,
            &format!("{explicit}/versions?cursor=some%3Acursor"),
            None,
        ),
        (
            &["append", "--request-id", ID, "--file", file],
            Method::POST,
            &explicit,
            Some(json!({"request_id":ID,"entry":"journal text"})),
        ),
        (
            &[
                "rewrite",
                "--request-id",
                ID,
                "--base-version",
                "2",
                "--file",
                file,
            ],
            Method::PUT,
            &explicit,
            Some(json!({"request_id":ID,"base_version":2,"body":"journal text"})),
        ),
    ];
    for (n, (args, method, expected_path, body)) in calls.iter().enumerate() {
        let mut command = run((n != 0).then_some("lab/ops"), args);
        if n == 0 {
            command.env("SHUNT_PROJECT", "lab/from-env");
        }
        assert_eq!(
            parse_report(bounded_output(command).await),
            json!({"ok":true})
        );
        assert_eq!(
            &seen.try_recv().unwrap(),
            &(method.clone(), (*expected_path).to_owned(), body.clone())
        );
        assert!(seen.try_recv().is_err(), "journal made an extra request");
    }
    assert_eq!(
        parse_report(bounded_output(run(Some("work/ops"), &["show"])).await),
        json!({"ok":true})
    );
    assert_eq!(
        seen.try_recv().unwrap(),
        (
            Method::GET,
            explicit.replacen("/instances/lab", "/instances/work", 1),
            None
        )
    );
    assert!(seen.try_recv().is_err());
    for project in [None, Some("auto"), Some("ops/other/extra")] {
        assert!(
            !bounded_output(run(project, &["show"]))
                .await
                .status
                .success()
        );
        assert!(seen.try_recv().is_err(), "invalid scope reached the server");
    }
    server.abort();
}

#[tokio::test]
async fn integration_context_and_journal_use_one_instance_project_request() {
    const KEY: &str = "sk-she-synthetic-maintenance";
    const ID: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (send, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, bytes: axum::body::Bytes| {
                let send = send.clone();
                async move {
                    assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
                    let body = (!bytes.is_empty())
                        .then(|| serde_json::from_slice::<Value>(&bytes).unwrap());
                    send.send((method, uri.to_string(), body)).unwrap();
                    Json(json!({}))
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("context.json");
    let text = directory.path().join("entry.txt");
    let payload = json!({
        "scope":{"scope":"project","project_id":"ops"},"position":0,"name":"guide",
        "payload":{"kind":"prompt","body":"fixture","required":true},
    });
    std::fs::write(&file, payload.to_string()).unwrap();
    std::fs::write(&text, "fixture").unwrap();
    let file = file.to_str().unwrap();
    let text = text.to_str().unwrap();
    let context = "/instances/work/v1/projects/ops/context/items";
    let item = format!("{context}/{ID}");
    let journal = format!("/instances/work/v1/projects/ops/states/{ID}/journal");
    let run = |args: &[&str]| {
        let mut cmd = cli();
        cmd.env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", KEY)
            .env("SHUNT_PROJECT", "not-selected")
            .args(["--project", "work/ops"])
            .args(args);
        cmd
    };
    for (args, method, path, body) in [
        (
            vec!["context", "list"],
            Method::GET,
            context.to_owned(),
            None,
        ),
        (
            vec!["context", "show", ID, "--revision", "2"],
            Method::GET,
            format!("{item}?revision=2"),
            None,
        ),
        (
            vec!["context", "put", ID, "--base-revision", "1", "--file", file],
            Method::PUT,
            item.clone(),
            Some(json!({"base_revision":1,"item":payload})),
        ),
        (
            vec!["context", "delete", ID, "--base-revision", "2"],
            Method::DELETE,
            format!("{item}?base_revision=2"),
            None,
        ),
        (
            vec!["journal", "show", "--state", ID, "--version", "1"],
            Method::GET,
            format!("{journal}?version=1"),
            None,
        ),
        (
            vec!["journal", "history", "--state", ID],
            Method::GET,
            format!("{journal}/versions"),
            None,
        ),
        (
            vec![
                "journal",
                "append",
                "--state",
                ID,
                "--request-id",
                ID,
                "--file",
                text,
            ],
            Method::POST,
            journal.clone(),
            Some(json!({"request_id":ID,"entry":"fixture"})),
        ),
        (
            vec![
                "journal",
                "rewrite",
                "--state",
                ID,
                "--request-id",
                ID,
                "--base-version",
                "1",
                "--file",
                text,
            ],
            Method::PUT,
            journal,
            Some(json!({"request_id":ID,"base_version":1,"body":"fixture"})),
        ),
    ] {
        parse_report(bounded_output(run(&args)).await);
        assert_eq!(seen.try_recv().unwrap(), (method, path, body), "{args:?}");
        assert!(seen.try_recv().is_err(), "{args:?} made an extra request");
    }
    let help = bounded_output(run(&["--help"])).await;
    let help = String::from_utf8(help.stdout).unwrap();
    for command in ["context", "journal"] {
        assert!(
            help.lines()
                .any(|line| line.split_whitespace().next() == Some(command))
        );
    }
    assert!(seen.try_recv().is_err());
    server.abort();
}

#[tokio::test]
async fn direct_issue_watch_opens_only_one_scoped_request() {
    const KEY: &str = "sk-shu-fixture-only";
    const ISSUE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let tx = tx.clone();
            async move {
                assert_eq!(
                    headers["authorization"].to_str().unwrap(),
                    format!("Bearer {KEY}")
                );
                tx.send((method, uri)).unwrap();
                (
                    [(reqwest::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"type\":\"opened\",\"high_water\":9}\n\n",
                )
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let run = |extra: &[&str], issue| {
        let mut cmd = cli();
        cmd.env("SHUNT_API_KEY", KEY)
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_PROJECT", "lab/ops")
            .args(extra)
            .args([
                "issue",
                "watch",
                issue,
                "--kind",
                "blocker_completed",
                "--snapshot",
                "--after",
                "8",
            ]);
        cmd
    };
    for (flags, reference, path) in [
        (
            &[][..],
            "lab/ops/42",
            "/instances/lab/v1/projects/ops/issues/42/activity",
        ),
        (
            &[][..],
            "42",
            "/instances/lab/v1/projects/ops/issues/42/activity",
        ),
        (
            &["--project", "lab/ops"],
            ISSUE,
            "/instances/lab/v1/projects/ops/issues/aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa/activity",
        ),
    ] {
        let out = bounded_output(run(flags, reference)).await;
        assert_eq!(parse_report(out), json!({"type":"opened","high_water":9}));
        let (method, uri) = received.try_recv().unwrap();
        assert_eq!(method, Method::GET);
        assert_eq!(uri.path(), path);
        let query: Vec<_> = uri.query().unwrap().split('&').collect();
        assert_eq!(
            query,
            ["snapshot=true", "after=8", "kind=blocker_completed"]
        );
        assert!(received.try_recv().is_err());
    }
    let mut from_instance = cli();
    from_instance
        .env("SHUNT_API_KEY", KEY)
        .env("SHUNT_SERVER", &origin)
        .env("SHUNT_PROJECT", "elsewhere/ops")
        .args(["--instance", "lab", "issue", "watch", ISSUE]);
    assert_eq!(
        parse_report(bounded_output(from_instance).await),
        json!({"type":"opened","high_water":9})
    );
    let (method, uri) = received.try_recv().unwrap();
    assert_eq!(method, Method::GET);
    assert_eq!(
        uri.path(),
        format!("/instances/lab/v1/issues/{ISSUE}/activity")
    );
    assert!(received.try_recv().is_err());

    let mut no_scope = cli();
    no_scope
        .env("SHUNT_API_KEY", KEY)
        .env("SHUNT_SERVER", &origin)
        .args(["issue", "watch", ISSUE]);
    let missing = bounded_output(no_scope).await;
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("select a project as instance/project")
    );
    assert!(received.try_recv().is_err());

    let conflict = bounded_output(run(&["--project", "wrong"], "lab/ops/42")).await;
    assert!(!conflict.status.success());
    assert!(received.try_recv().is_err());
    for prefix in ["shu", "shr"] {
        let mut cmd = cli();
        cmd.env("SHUNT_API_KEY", format!("sk-{prefix}-fixture"))
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_AGENT_RUN", ISSUE)
            .env("SHUNT_AGENT_EXECUTION", ISSUE)
            .args(["--instance", "lab", "issue", "watch", "--queue"]);
        let output = bounded_output(cmd).await;
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("watch an individual issue"),
            "{output:?}"
        );
        assert!(received.try_recv().is_err());
    }
    server.abort();
}

#[tokio::test]
async fn integration_watch_uses_one_qualified_open_request() {
    const KEY: &str = "sk-she-fixture";
    const TOKEN: &str = "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz";
    const ISSUE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let requests = requests.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer sk-she-fixture");
                assert_eq!(headers["accept"], "text/event-stream");
                assert_eq!(headers["last-event-id"], TOKEN);
                requests.send((method, uri)).unwrap();
                (
                    [("content-type", "text/event-stream")],
                    format!(
                        "id: {TOKEN}\ndata: {{\"type\":\"page\",\"events\":[],\"more\":false}}\n\n"
                    ),
                )
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let run = |args: &[&str], env: Option<&str>| {
        let mut cli = cli();
        cli.env("SHUNT_API_KEY", KEY).env("SHUNT_SERVER", &origin);
        if let Some(project) = env {
            cli.env("SHUNT_PROJECT", project);
        }
        cli.args(args);
        cli
    };
    for (args, env, path) in [
        (
            &["--project", "lab/ops", "issue", "watch", "--queue"][..],
            Some("other/other"),
            "/instances/lab/v1/projects/ops/activity",
        ),
        (
            &["issue", "watch", "--queue"][..],
            Some("lab/ops"),
            "/instances/lab/v1/projects/ops/activity",
        ),
        (
            &["issue", "watch", "lab/ops/42"][..],
            Some("other/other"),
            "/instances/lab/v1/projects/ops/issues/42/activity",
        ),
        (
            &["issue", "watch", "42"][..],
            Some("lab/ops"),
            "/instances/lab/v1/projects/ops/issues/42/activity",
        ),
        (
            &["--project", "lab/ops", "issue", "watch", ISSUE][..],
            None,
            "/instances/lab/v1/projects/ops/issues/aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa/activity",
        ),
    ] {
        let mut command = run(args, env);
        command.args(["--after", TOKEN]);
        assert_eq!(
            parse_report(bounded_output(command).await),
            json!({"type":"page","events":[],"more":false,"through":TOKEN})
        );
        let (method, uri) = received.try_recv().unwrap();
        assert_eq!(method, Method::GET);
        assert_eq!(uri.path(), path);
        assert!(uri.query().is_none());
        assert!(received.try_recv().is_err());
    }
    for args in [
        &["issue", "watch", "--queue"][..],
        &["--instance", "lab", "issue", "watch", ISSUE][..],
        &["issue", "watch", "42"][..],
        &["--project", "lab/wrong", "issue", "watch", "lab/ops/42"][..],
        &[
            "--project",
            "lab/ops",
            "issue",
            "watch",
            "--queue",
            "--state",
            ISSUE,
        ][..],
        &["issue", "watch", "lab/ops/42", "--after", "0"][..],
        &[
            "issue",
            "watch",
            "lab/ops/42",
            "--after",
            TOKEN,
            "--snapshot",
        ][..],
    ] {
        let output = bounded_output(run(args, None)).await;
        assert!(!output.status.success(), "{output:?}");
        assert!(received.try_recv().is_err());
    }
    server.abort();
}

#[tokio::test]
async fn issue_watch_uses_one_open_request_and_fails_on_interrupted_replay() {
    use tokio::io::AsyncBufReadExt;

    const RUN: &str = "86c3e54b-8d0d-41ae-a340-64f4919d4ebb";
    const EXECUTION: &str = "ba963a49-dfc8-4c6c-a591-538a93e10b61";
    const ISSUE: &str = "e531de26-439a-45ad-9413-778ec1850e62";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
    let fail = std::sync::Arc::new(tokio::sync::Notify::new());
    let trigger = fail.clone();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let requests = requests.clone();
            let trigger = trigger.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer sk-shr-fixture-only");
                assert_eq!(headers["accept"], "text/event-stream");
                let interrupted = uri.query().unwrap().contains("after=0");
                let instance = headers.get("shunt-expect-instance").cloned();
                let foreign = instance.as_ref().is_some_and(|value| value == "lab");
                requests.send((method, uri, instance)).unwrap();
                if foreign {
                    return Err(StatusCode::NOT_FOUND);
                }
                let body = async_stream::stream! {
                    yield Ok::<_, std::io::Error>("data: {\"type\":\"opened\",\"high_water\":\"cursor\"}\n\n");
                    if interrupted {
                        yield Ok("data: {\"type\":\"replay\",\"event\":{}}\n\n");
                        trigger.notified().await;
                        yield Err(std::io::Error::other("fixture read error"));
                    }
                };
                Ok(([("content-type", "text/event-stream")], axum::body::Body::from_stream(body)))
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let command = |selected: Option<&str>| {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", "sk-shr-fixture-only")
            .env("SHUNT_PROJECT", "ignored-by-run")
            .env("SHUNT_AGENT_RUN", RUN)
            .env("SHUNT_AGENT_EXECUTION", EXECUTION);
        if let Some(project) = selected {
            command.args(["--project", project]);
        }
        command.args(["issue", "watch"]);
        command
    };
    let mut expect = |path: &str, snapshot: bool, after: Option<&str>, instance: Option<&str>| {
        let (method, uri, assertion) = received.try_recv().unwrap();
        assert_eq!(method, Method::GET);
        assert_eq!(uri.path(), path);
        assert_eq!(
            assertion.as_ref().map(|value| value.to_str().unwrap()),
            instance
        );
        let mut query = uri
            .query()
            .unwrap()
            .split('&')
            .map(|field| field.split_once('=').unwrap())
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(query.remove("run_id"), Some(RUN));
        assert_eq!(query.remove("execution_id"), Some(EXECUTION));
        assert_eq!(
            query.remove("snapshot"),
            Some(if snapshot { "true" } else { "false" })
        );
        assert_eq!(query.remove("after"), after);
        assert!(query.is_empty());
        assert!(
            received.try_recv().is_err(),
            "unexpected preflight or second request"
        );
    };
    for (selected, args, project, operand, snapshot, after, instance) in [
        (None, vec![ISSUE], "auto", ISSUE, false, None, None),
        (
            None,
            vec!["42", "--snapshot"],
            "auto",
            "42",
            true,
            None,
            None,
        ),
        (
            None,
            vec!["ops/42", "--after", "opaque-token"],
            "ops",
            "42",
            false,
            Some("opaque-token"),
            None,
        ),
        (
            Some("work/ops"),
            vec![ISSUE],
            "ops",
            ISSUE,
            false,
            None,
            Some("work"),
        ),
        (
            Some("work/ops"),
            vec!["42"],
            "ops",
            "42",
            false,
            None,
            Some("work"),
        ),
        (
            Some("ops"),
            vec!["work/ops/42"],
            "ops",
            "42",
            false,
            None,
            Some("work"),
        ),
        (
            Some("lab/ops"),
            vec![ISSUE],
            "ops",
            ISSUE,
            false,
            None,
            Some("lab"),
        ),
    ] {
        let mut cmd = command(selected);
        cmd.args(args);
        let output = bounded_output(cmd).await;
        if instance == Some("lab") {
            assert!(!output.status.success() && output.stdout.is_empty());
            assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 404"));
        } else {
            assert_eq!(
                parse_report(output),
                json!({"type":"opened","high_water":"cursor"})
            );
        }
        expect(
            &format!("/v1/projects/{project}/issues/{operand}/activity"),
            snapshot,
            after,
            instance,
        );
    }

    let mut interrupted = tokio::process::Command::from(command(None));
    interrupted
        .args(["42", "--after", "0"])
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = interrupted.spawn().unwrap();
    let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    for expected in ["opened", "replay"] {
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap()["type"],
            expected
        );
    }
    expect(
        "/v1/projects/auto/issues/42/activity",
        false,
        Some("0"),
        None,
    );
    fail.notify_one();
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("activity stream interrupted"), "{stderr}");
    assert!(!stderr.contains("fixture read error"), "{stderr}");

    for (selected, reason) in [
        ("lab/ops", "run issue references cannot cross instances"),
        ("work/other", "--project does not match the issue reference"),
    ] {
        let mut cmd = command(Some(selected));
        cmd.arg("work/ops/42");
        let output = bounded_output(cmd).await;
        assert!(!output.status.success() && output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason));
        assert!(
            received.try_recv().is_err(),
            "unexpected request for conflicting scope"
        );
    }
    server.abort();
}

#[tokio::test]
async fn issue_labels_make_one_qualified_request() {
    const ISSUE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
                let sent = sent.clone();
                async move {
                    sent.send((method, uri, headers["authorization"].clone(), body))
                        .unwrap();
                    Json(json!({"version":5,"labels":["Manual check"]}))
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    for (args, method, path, edit) in [
        (
            vec!["issue", "label", "list", "lab/ops/42"],
            Method::GET,
            "/instances/lab/v1/projects/ops/issues/42/labels".to_owned(),
            Value::Null,
        ),
        (
            vec![
                "--project",
                "lab/ops",
                "issue",
                "label",
                "add",
                ISSUE,
                "Manual check",
                "--base-version",
                "4",
            ],
            Method::PATCH,
            format!("/instances/lab/v1/projects/ops/issues/{ISSUE}/labels"),
            json!({"operation":"add","label":"Manual check","base_version":4}),
        ),
        (
            vec![
                "issue",
                "label",
                "remove",
                "42",
                "Manual check",
                "--base-version",
                "5",
            ],
            Method::PATCH,
            "/instances/lab/v1/projects/fallback/issues/42/labels".to_owned(),
            json!({"operation":"remove","label":"Manual check","base_version":5}),
        ),
    ] {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_PROJECT", "lab/fallback")
            .env("SHUNT_API_KEY", "sk-shu-label-fixture")
            .args(args);
        assert_eq!(
            parse_report(bounded_output(command).await),
            json!({"version":5,"labels":["Manual check"]})
        );
        let (actual_method, uri, bearer, body) = received.try_recv().unwrap();
        assert_eq!(actual_method, method);
        assert_eq!(uri.path(), path);
        assert!(uri.query().is_none());
        assert_eq!(bearer, "Bearer sk-shu-label-fixture");
        if edit.is_null() {
            assert!(body.is_empty());
        } else {
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), edit);
        }
        assert!(received.try_recv().is_err(), "unexpected label request");
    }
    for credential in ["sk-shr-run", "sk-shn-runner"] {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", credential)
            .args(["issue", "label", "list", "lab/ops/42"]);
        assert!(!bounded_output(command).await.status.success());
        assert!(received.try_recv().is_err());
    }
    let mut denied = cli();
    denied
        .env("SHUNT_SERVER", &origin)
        .env("SHUNT_API_KEY", "sk-shr-run")
        .args([
            "issue",
            "label",
            "add",
            "lab/ops/42",
            "new",
            "--base-version",
            "5",
        ]);
    assert!(!bounded_output(denied).await.status.success());
    assert!(received.try_recv().is_err());
    server.abort();
}

#[tokio::test]
async fn integration_comment_makes_one_qualified_request() {
    const KEY: &str = "sk-she-synthetic-comment";
    const ISSUE: &str = "eb0faf33-2116-4cbd-89ee-173476481c96";
    const REQUEST: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
                let sent = sent.clone();
                async move {
                    let body = serde_json::from_slice::<Value>(&body).unwrap();
                    sent.send((
                        method,
                        uri.to_string(),
                        headers["authorization"].clone(),
                        body,
                    ))
                    .unwrap();
                    Json(json!({"issue_version":3,"sequence":9}))
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    let command = || {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", KEY);
        command
    };
    for (project, issue, wire) in [
        (None, "work/ops/42", "42"),
        (Some("work/ops"), "42", "42"),
        (Some("work/ops"), ISSUE, ISSUE),
    ] {
        let mut cmd = command();
        if let Some(project) = project {
            cmd.env("SHUNT_PROJECT", project);
        }
        cmd.args([
            "issue",
            "comment",
            issue,
            "--base-version",
            "2",
            "--request-id",
            REQUEST,
            "--body",
            "CI queued",
        ]);
        assert_eq!(
            parse_report(bounded_output(cmd).await),
            json!({"issue_version":3,"sequence":9})
        );
        let (method, path, bearer, body) = seen.try_recv().unwrap();
        assert_eq!(method, Method::POST);
        assert_eq!(
            path,
            format!("/instances/work/v1/projects/ops/issues/{wire}/comments")
        );
        assert_eq!(bearer, format!("Bearer {KEY}"));
        assert_eq!(
            body,
            json!({"base_version":2,"blind":false,"request_id":REQUEST,"body":"CI queued"})
        );
        assert!(seen.try_recv().is_err(), "comment made an extra request");
    }
    for args in [
        &[
            "issue",
            "comment",
            "42",
            "--blind",
            "--body",
            "missing scope",
        ][..],
        &[
            "--project",
            "work/peer",
            "issue",
            "comment",
            "work/ops/42",
            "--blind",
            "--body",
            "mismatched scope",
        ],
    ] {
        let mut cmd = command();
        cmd.args(args);
        assert!(!bounded_output(cmd).await.status.success());
        assert!(seen.try_recv().is_err(), "invalid scope reached the server");
    }
    server.abort();
}

#[tokio::test]
async fn direct_comment_edits_and_history_make_one_scoped_request_each() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (seen, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
                let seen = seen.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer sk-shu-fixture");
                    let body =
                        (!body.is_empty()).then(|| serde_json::from_slice::<Value>(&body).unwrap());
                    seen.send((method, uri.to_string(), body)).unwrap();
                    Json(json!({}))
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    let request_id = "5dfad185-68e4-4a37-9ded-f2996f309838";
    const ISSUE: &str = "eb0faf33-2116-4cbd-89ee-173476481c96";
    for (project, args, expected) in [
        (
            None,
            &[
                "comment-edit",
                "lab/ops/42",
                "3",
                "--base-revision",
                "2",
                "--request-id",
                request_id,
                "--body",
                "New note",
            ][..],
            (
                Method::PATCH,
                "/instances/lab/v1/projects/ops/issues/42/comments/3".to_owned(),
                Some(json!({
                    "base_revision":2,"request_id":request_id,"body":"New note",
                })),
            ),
        ),
        (
            None,
            &["comment-history", "lab/ops/42", "3", "--after", "1"][..],
            (
                Method::GET,
                "/instances/lab/v1/projects/ops/issues/42/comments/3/history?after=1".to_owned(),
                None,
            ),
        ),
        (
            Some("lab/explicit"),
            &["comment-history", ISSUE, "3"][..],
            (
                Method::GET,
                format!("/instances/lab/v1/projects/explicit/issues/{ISSUE}/comments/3/history"),
                None,
            ),
        ),
        (
            None,
            &["comment-history", ISSUE, "3"][..],
            (
                Method::GET,
                format!("/instances/lab/v1/projects/ambient/issues/{ISSUE}/comments/3/history"),
                None,
            ),
        ),
    ] {
        let mut command = cli();
        command
            .env("SHUNT_API_KEY", "sk-shu-fixture")
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_PROJECT", "lab/ambient");
        if let Some(project) = project {
            command.args(["--project", project]);
        }
        command.arg("issue").args(args);
        let output = bounded_output(command).await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(requests.try_recv().unwrap(), expected);
        assert!(requests.try_recv().is_err());
    }
    let mut rejected = cli();
    rejected
        .env("SHUNT_API_KEY", "sk-shu-fixture")
        .env("SHUNT_SERVER", &origin)
        .args([
            "--project",
            "lab/different",
            "issue",
            "comment-history",
            "lab/ops/42",
            "3",
        ]);
    let output = bounded_output(rejected).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--project does not match"));
    assert!(
        requests.try_recv().is_err(),
        "mismatched project reached server"
    );
    for key in ["sk-shr-fixture", "sk-she-fixture"] {
        let mut command = cli();
        command
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", &origin)
            .args(["issue", "--help"]);
        let output = bounded_output(command).await;
        assert!(output.status.success());
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(!help.contains("comment-edit"), "{help}");
        assert_eq!(
            help.contains("comment-history"),
            key.starts_with("sk-she-"),
            "{help}"
        );
    }
    server.abort();
}

#[tokio::test]
async fn qualified_integration_preflight_makes_one_project_bound_request() {
    const ISSUE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let sent = sent.clone();
            async move {
                sent.send((method, uri, headers["authorization"].clone()))
                    .unwrap();
                Json(json!({"issue_id":ISSUE}))
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    for (args, path) in [
        (
            vec!["--project", "lab/ops", "issue", "actions", ISSUE],
            format!("/instances/lab/v1/integration/projects/ops/issues/{ISSUE}/workflow"),
        ),
        (
            vec!["issue", "actions", "lab/ops/42"],
            "/instances/lab/v1/integration/projects/ops/issues/42/workflow".into(),
        ),
        (
            vec!["issue", "actions", ISSUE],
            format!("/instances/lab/v1/integration/projects/ops/issues/{ISSUE}/workflow"),
        ),
    ] {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_PROJECT", "lab/ops")
            .env("SHUNT_API_KEY", "sk-she-test")
            .args(args);
        assert_eq!(
            parse_report(bounded_output(command).await),
            json!({"issue_id":ISSUE})
        );
        let (method, uri, bearer) = received.try_recv().unwrap();
        assert_eq!(method, Method::GET);
        assert_eq!(uri.to_string(), path);
        assert_eq!(bearer, "Bearer sk-she-test");
        assert!(received.try_recv().is_err());
    }
    let mut invalid = cli();
    invalid
        .env("SHUNT_SERVER", &url)
        .env("SHUNT_API_KEY", "sk-she-test")
        .args(["--project", "auto", "issue", "actions", ISSUE]);
    assert!(!bounded_output(invalid).await.status.success());
    assert!(received.try_recv().is_err());
    server.abort();
}

#[tokio::test]
async fn integration_transition_uses_one_request_without_project_fallback() {
    const ISSUE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const FIRST: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const SECOND: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
                let sent = sent.clone();
                async move {
                    let rejected = uri.path().contains("/projects/missing/");
                    sent.send((method, uri, headers["authorization"].clone(), body))
                        .unwrap();
                    let status = if rejected {
                        StatusCode::NOT_FOUND
                    } else {
                        StatusCode::OK
                    };
                    (status, Json(json!({"issue_id":ISSUE})))
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    let transition = |project: Option<&str>, issue: &str| {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_PROJECT", "not-selected-for-an-integration")
            .env("SHUNT_API_KEY", "sk-she-test");
        if let Some(project) = project {
            command.args(["--project", project]);
        }
        command.args([
            "issue",
            "transition",
            issue,
            "accept",
            "--base-version",
            "7",
            "--workflow-revision",
            "3",
            "--evidence-version",
            FIRST,
            "--evidence-version",
            SECOND,
        ]);
        command
    };
    for (project, reference, path, success) in [
        (
            Some("lab/ops"),
            ISSUE,
            format!("/v1/integration/projects/ops/issues/{ISSUE}/transition/accept"),
            true,
        ),
        (
            Some("lab/ops"),
            "42",
            "/v1/integration/projects/ops/issues/42/transition/accept".into(),
            true,
        ),
        (
            None,
            "lab/ops/42",
            "/v1/integration/projects/ops/issues/42/transition/accept".into(),
            true,
        ),
        (
            Some("lab/missing"),
            ISSUE,
            format!("/v1/integration/projects/missing/issues/{ISSUE}/transition/accept"),
            false,
        ),
    ] {
        let result = bounded_output(transition(project, reference)).await;
        if success {
            assert_eq!(parse_report(result), json!({"issue_id": ISSUE}));
        } else {
            assert!(!result.status.success());
            assert!(String::from_utf8_lossy(&result.stderr).contains("HTTP 404"));
        }
        let (method, uri, bearer, body) = received.try_recv().unwrap();
        assert_eq!(method, Method::POST);
        assert_eq!(uri.to_string(), format!("/instances/lab{path}"));
        assert_eq!(bearer, "Bearer sk-she-test");
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"base_version":7,"workflow_revision":3,"evidence_versions":[FIRST,SECOND]})
        );
        assert!(received.try_recv().is_err());
    }
    for (project, issue) in [
        (None, "42"),
        (None, ISSUE),
        (Some("auto"), ISSUE),
        (Some("other"), "lab/ops/42"),
    ] {
        assert!(
            !bounded_output(transition(project, issue))
                .await
                .status
                .success()
        );
        assert!(received.try_recv().is_err());
    }
    server.abort();
}

#[tokio::test]
async fn qualified_issue_show_uses_one_instance_scoped_request() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri| {
            let sent = sent.clone();
            async move {
                sent.send((method, uri)).unwrap();
                Json(json!({"number": 42}))
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let command = || {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", "sk-shu-fixture");
        command
    };
    for (args, project) in [
        (vec!["issue", "show", "work/ops/42"], None),
        (vec!["issue", "show", "42"], Some("work/ops")),
        (
            vec!["--project", "work/ops", "issue", "show", "42"],
            Some("lab/ops"),
        ),
    ] {
        let mut cmd = command();
        cmd.args(args);
        if let Some(project) = project {
            cmd.env("SHUNT_PROJECT", project);
        }
        assert_eq!(
            parse_report(bounded_output(cmd).await),
            json!({"number": 42})
        );
        let (method, uri) = received.try_recv().unwrap();
        assert_eq!(method, Method::GET);
        assert_eq!(uri.path(), "/instances/work/v1/projects/ops/issues/42");
        assert!(received.try_recv().is_err());
    }
    for args in [
        vec!["--project", "lab/ops", "issue", "show", "work/ops/42"],
        vec!["--instance", "lab", "issue", "show", "work/ops/42"],
    ] {
        let mut cmd = command();
        cmd.args(args);
        assert!(!bounded_output(cmd).await.status.success());
        assert!(received.try_recv().is_err());
    }
    server.abort();
}

#[tokio::test]
async fn project_list_selects_the_instance_in_one_request_or_fails_locally() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri| {
            let sent = sent.clone();
            async move {
                let body = if uri.path().ends_with("/key") {
                    json!({
                        "integration_id":"5dfad185-68e4-4a37-9ded-f2996f309838",
                        "credential_id":null,
                        "version":"key-v1.5dfad185-68e4-4a37-9ded-f2996f309838.1.-"
                    })
                } else {
                    json!({"items": [], "next_cursor": null})
                };
                sent.send((method, uri)).unwrap();
                Json(body)
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let command = || {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", "sk-shu-fixture");
        command
    };
    for (project, env_instance, flag, expected) in [
        ("work/ops", None, None, "work"),
        ("work/ops", Some("lab"), None, "lab"),
        ("work/ops", Some("lab"), Some("test"), "test"),
        ("not-qualified", Some("lab"), None, "lab"),
    ] {
        let mut cmd = command();
        cmd.env("SHUNT_PROJECT", project);
        if let Some(instance) = env_instance {
            cmd.env("SHUNT_INSTANCE", instance);
        }
        if let Some(instance) = flag {
            cmd.args(["--instance", instance]);
        }
        cmd.args(["project", "list", "--after", "ops"]);
        assert_eq!(
            parse_report(bounded_output(cmd).await),
            json!({"items": [], "next_cursor": null})
        );
        let (method, uri) = received.try_recv().unwrap();
        assert_eq!(method, Method::GET);
        assert_eq!(
            uri.to_string(),
            format!("/instances/{expected}/v1/projects?after=ops")
        );
        assert!(
            received.try_recv().is_err(),
            "project list made an extra request"
        );
    }

    for project in [None, Some("ops"), Some("work/ops/extra"), Some("work/auto")] {
        let mut cmd = command();
        if let Some(project) = project {
            cmd.env("SHUNT_PROJECT", project);
        }
        cmd.args(["project", "list"]);
        let output = bounded_output(cmd).await;
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("project list requires --instance"),
            "{output:?}"
        );
        assert!(received.try_recv().is_err(), "invalid scope sent a request");
    }
    const ID: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    for (args, path) in [
        (&["workflow", "list"][..], "/v1/workflows".to_owned()),
        (
            &["workflow", "list", "--after", ID],
            format!("/v1/workflows?after={ID}"),
        ),
        (&["workflow", "show", ID], format!("/v1/workflows/{ID}")),
        (&["agent", "list"], "/v1/agents".to_owned()),
        (&["agent", "history", ID], format!("/v1/agents/{ID}")),
        (&["member", "list"], "/v1/members".to_owned()),
        (
            &["integration", "key", "show", "ci"],
            "/v1/integrations/ci/key".to_owned(),
        ),
        (
            &["integration", "grant", "show", "ci"],
            "/v1/integrations/ci/grant".to_owned(),
        ),
    ] {
        let mut cmd = command();
        cmd.args(args);
        let missing = bounded_output(cmd).await;
        assert!(!missing.status.success(), "{args:?}: {missing:?}");
        assert!(String::from_utf8_lossy(&missing.stderr).contains("requires --instance"));
        assert!(
            received.try_recv().is_err(),
            "missing instance made a request"
        );

        let mut cmd = command();
        cmd.env("SHUNT_PROJECT", "work/ops").args(args);
        let output = bounded_output(cmd).await;
        assert!(output.status.success(), "{args:?}: {output:?}");
        let (method, uri) = received.try_recv().unwrap();
        assert_eq!(method, Method::GET);
        assert_eq!(uri.to_string(), format!("/instances/work{path}"));
        assert!(
            received.try_recv().is_err(),
            "instance read made an extra request"
        );
    }

    for args in [
        &["agent", "cancel", ID][..],
        &["member", "revoke", "alice"],
        &[
            "integration",
            "key",
            "register",
            "ci",
            "--key-out",
            "unused.key",
        ],
        &["workflow", "create", "unused.json"],
        &["restore", "activate", ID, "--original-fenced"],
    ] {
        let mut cmd = command();
        cmd.env("SHUNT_PROJECT", "work/ops").args(args);
        let output = bounded_output(cmd).await;
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("select an instance with --instance")
        );
        assert!(
            received.try_recv().is_err(),
            "instance write used the project fallback"
        );
    }
    server.abort();
}

#[tokio::test]
async fn deployment_project_commands_route_locally_without_lookup() {
    const ID: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri| {
            let sent = sent.clone();
            async move {
                let list = uri.path().ends_with("/issues");
                sent.send((method, uri)).unwrap();
                Json(if list {
                    json!({"items":[{"issue_id": ID, "number":42, "title":"Scoped fixture",
                           "version":1, "workflow_revision":1, "workflow_state":"ready"}],
                           "next_cursor": null})
                } else {
                    json!({})
                })
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let command = |project: Option<&str>| {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", "sk-shu-fixture");
        if let Some(project) = project {
            command.env("SHUNT_PROJECT", project);
        }
        command
    };
    let mut assert_request = |method, path: &str| {
        let (actual, uri) = received.try_recv().unwrap();
        assert_eq!(actual, method);
        assert_eq!(uri.to_string(), path);
        assert!(received.try_recv().is_err());
    };
    let mut list = command(Some("work/ops"));
    list.args(["issue", "list"]);
    let listing = bounded_output(list).await;
    assert!(listing.status.success(), "{listing:?}");
    let listing = String::from_utf8(listing.stdout).unwrap();
    let reference = listing
        .lines()
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    assert_eq!(reference, "work/ops/42");
    assert_request(Method::GET, "/instances/work/v1/projects/ops/issues");
    let mut show = command(None);
    show.args(["issue", "show", reference]);
    parse_report(bounded_output(show).await);
    assert_request(Method::GET, "/instances/work/v1/projects/ops/issues/42");

    for (args, path) in [
        (
            vec!["issue", "show", ID],
            format!("/instances/work/v1/projects/ops/issues/{ID}"),
        ),
        (
            vec!["issue", "comments", ID],
            format!("/instances/work/v1/projects/ops/issues/{ID}/comments"),
        ),
        (
            vec!["artifact", "current", ID, "proof"],
            format!("/instances/work/v1/projects/ops/issues/{ID}/artifacts?name=proof"),
        ),
        (
            vec!["context", "list"],
            "/instances/work/v1/projects/ops/context/items".into(),
        ),
        (
            vec!["project", "show"],
            "/instances/work/v1/projects/ops/pickup".into(),
        ),
    ] {
        let mut cmd = command(Some("work/ops"));
        cmd.args(args);
        let output = bounded_output(cmd).await;
        assert!(output.status.success(), "{output:?}");
        assert_request(Method::GET, &path);
    }

    let mut comments = command(Some("lab/ops"));
    comments.args(["--project", "work/ops", "issue", "comments", ID]);
    assert!(bounded_output(comments).await.status.success());
    assert_request(
        Method::GET,
        &format!("/instances/work/v1/projects/ops/issues/{ID}/comments"),
    );

    let mut close = command(None);
    close.args([
        "issue",
        "transition",
        "work/ops/42",
        "close",
        "--base-version",
        "1",
        "--workflow-revision",
        "1",
    ]);
    let result = bounded_output(close).await;
    assert!(result.status.success(), "{result:?}");
    assert_request(
        Method::POST,
        "/instances/work/v1/projects/ops/issues/42/transition/close",
    );

    let mut block = command(None);
    block.args(["issue", "block", "work/ci/7", "work/ops/42"]);
    let output = bounded_output(block).await;
    assert!(output.status.success(), "{output:?}");
    assert_request(
        Method::PUT,
        "/instances/work/v1/issues/42/blockers/7?dependent_project=ops&prerequisite_project=ci",
    );

    const TARGET: &str = "b1301114-3b77-4aae-9bac-37bfbe912aad";
    for (verb, method) in [("block", Method::PUT), ("unblock", Method::DELETE)] {
        let mut cmd = command(Some("work/ops"));
        cmd.args(["issue", verb, ID, TARGET]);
        let output = bounded_output(cmd).await;
        assert!(output.status.success(), "{output:?}");
        assert_request(
            method,
            &format!("/instances/work/v1/issues/{TARGET}/blockers/{ID}"),
        );
    }
    let mut duplicate = command(Some("work/ops"));
    duplicate.args(["issue", "duplicate", "add", ID, TARGET]);
    let output = bounded_output(duplicate).await;
    assert!(output.status.success(), "{output:?}");
    assert_request(
        Method::POST,
        &format!("/instances/work/v1/projects/ops/issues/{ID}/duplicate"),
    );
    let mut foreign = command(None);
    foreign.args(["issue", "block", "work/ops/42", "lab/ci/7"]);
    let output = bounded_output(foreign).await;
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot cross instances"));
    assert!(received.try_recv().is_err());
    for verb in ["move", "approve", "reject"] {
        let mut cmd = command(None);
        cmd.env("SHUNT_API_KEY", "sk-she-fixture").args([
            "--project",
            "lab/ops",
            "issue",
            verb,
            "work/ops/42",
        ]);
        if verb == "move" {
            cmd.args(["--state", ID]);
        }
        cmd.args(["--base-version", "1"]);
        let output = bounded_output(cmd).await;
        assert!(!output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("--project does not match"));
        assert!(received.try_recv().is_err());
    }

    let mut label = command(None);
    label.args([
        "--project",
        "lab/ops",
        "issue",
        "label",
        "add",
        "work/ops/42",
        "triage",
        "--base-version",
        "1",
    ]);
    let output = bounded_output(label).await;
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("--project does not match"));
    assert!(received.try_recv().is_err());

    let mut attach = command(None);
    attach.env("SHUNT_API_KEY", "sk-shr-fixture").args([
        "--project",
        "lab/ops",
        "artifact",
        "attach",
        "42",
        "proof",
        "--link",
        "https://example.invalid",
        "--base-version",
        "1",
        "--request-id",
        ID,
    ]);
    let output = bounded_output(attach).await;
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("--project is not supported"));
    assert!(received.try_recv().is_err());
    server.abort();
}

#[tokio::test]
async fn qualified_project_create_sends_one_request_with_a_local_id() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app =
            Router::new().fallback(move |method: Method, uri: Uri, Json(body): Json<Value>| {
                let sent = sent.clone();
                async move {
                    sent.send((method, uri, body)).unwrap();
                    Json(json!({"id":"ops"}))
                }
            });
        axum::serve(listener, app).await.unwrap();
    });
    let build = |reference: &str, legacy_selector: bool| {
        let mut command = cli();
        command
            .env("SHUNT_API_KEY", "sk-shu-fixture")
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_PROJECT", "other/wrong");
        if legacy_selector {
            command.args(["--instance", "wrong"]);
        }
        command.args([
            "project",
            "create",
            reference,
            "--name",
            "Operations",
            "--workflow-id",
            "00000000-0000-0000-0000-000000000001",
            "--workflow-revision",
            "3",
        ]);
        command
    };
    assert_eq!(
        parse_report(bounded_output(build("work/ops", false)).await)["id"],
        "ops"
    );
    let (method, path, body) = received.try_recv().unwrap();
    assert_eq!(method, Method::POST);
    assert_eq!(path.path(), "/instances/work/v1/projects");
    assert_eq!(
        body,
        json!({
            "id":"ops","name":"Operations","workflow_id":"00000000-0000-0000-0000-000000000001",
            "workflow_revision":3,
        })
    );
    for (reference, legacy_selector) in [
        ("work/ops", true),
        ("work/auto", false),
        ("work/ops/extra", false),
    ] {
        let output = bounded_output(build(reference, legacy_selector)).await;
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
    }
    assert!(
        received.try_recv().is_err(),
        "unexpected project lookup or invalid request"
    );
    server.abort();
}

#[tokio::test]
async fn qualified_run_issue_operands_use_one_request_with_an_instance_assertion() {
    const RUN: &str = "aaaabbbb-1234-4321-abcd-987654321000";
    const ISSUE: &str = "30bb3c82-c19c-4c07-ae15-2c9f44405bc2";
    const EXECUTION: &str = "11112222-1234-4321-abcd-987654321000";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (send, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
                let send = send.clone();
                async move {
                    let foreign = headers
                        .get("shunt-expect-instance")
                        .is_some_and(|instance| instance == "lab");
                    send.send((method, uri, headers, body)).unwrap();
                    if foreign {
                        Err(StatusCode::NOT_FOUND)
                    } else {
                        Ok(Json(json!({})))
                    }
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    let command = || {
        let mut cmd = cli();
        cmd.env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", "sk-shr-test")
            .env("SHUNT_AGENT_RUN", RUN)
            .env("SHUNT_AGENT_EXECUTION", EXECUTION);
        cmd
    };
    let mut create = command();
    create.args([
        "issue",
        "create",
        "--title",
        "Relation",
        "--blocked-by",
        "work/ops/42",
        "--blocks",
        "work/ops/7",
    ]);
    assert!(bounded_output(create).await.status.success());
    let (method, uri, headers, body) = requests.try_recv().unwrap();
    assert_eq!(method, Method::POST);
    assert_eq!(uri.path(), format!("/v1/agents/{RUN}/issues"));
    assert_eq!(headers["shunt-expect-instance"], "work");
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["blocked_by"], json!(["ops/42"]));
    assert_eq!(body["blocks"], json!(["ops/7"]));
    assert!(requests.try_recv().is_err());

    for (selector, reference, expected_path, hint) in [
        (None, "42", "/v1/projects/auto/issues/42".to_owned(), None),
        (None, ISSUE, format!("/v1/issues/{ISSUE}"), None),
        (
            None,
            "ops/42",
            "/v1/projects/ops/issues/42".to_owned(),
            None,
        ),
        (
            None,
            "work/ops/42",
            "/v1/projects/ops/issues/42".to_owned(),
            Some("work"),
        ),
        (
            Some("work/ops"),
            ISSUE,
            format!("/v1/projects/ops/issues/{ISSUE}"),
            Some("work"),
        ),
        (
            Some("work/ops"),
            "42",
            "/v1/projects/ops/issues/42".to_owned(),
            Some("work"),
        ),
        (
            Some("ops"),
            "work/ops/42",
            "/v1/projects/ops/issues/42".to_owned(),
            Some("work"),
        ),
        (
            Some("lab/ops"),
            ISSUE,
            format!("/v1/projects/ops/issues/{ISSUE}"),
            Some("lab"),
        ),
    ] {
        let mut show = command();
        if let Some(selector) = selector {
            show.args(["--project", selector]);
        }
        show.args(["issue", "show", reference]);
        let output = bounded_output(show).await;
        if hint == Some("lab") {
            assert!(
                !output.status.success() && output.stdout.is_empty(),
                "{output:?}"
            );
            assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 404"));
        } else {
            assert!(output.status.success(), "{output:?}");
        }
        let (method, uri, headers, _) = requests.try_recv().unwrap();
        assert_eq!(method, Method::GET);
        assert_eq!(uri.path(), expected_path);
        assert_eq!(
            headers
                .get("shunt-expect-instance")
                .map(|h| h.to_str().unwrap()),
            hint
        );
        assert!(requests.try_recv().is_err());
    }
    for (project, message) in [
        ("lab/ops", "cannot cross instances"),
        ("work/other", "--project does not match the issue reference"),
    ] {
        let mut show = command();
        show.args(["--project", project, "issue", "show", "work/ops/42"]);
        let output = bounded_output(show).await;
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains(message));
        assert!(requests.try_recv().is_err());
    }
    let mut mixed = command();
    mixed.args([
        "issue",
        "create",
        "--title",
        "Wrong scope",
        "--blocked-by",
        "work/ops/42",
        "--blocks",
        "lab/ops/7",
    ]);
    let result = bounded_output(mixed).await;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("cannot cross instances"));
    assert!(requests.try_recv().is_err());
    server.abort();
}

#[tokio::test]
async fn integration_shared_reads_are_one_project_qualified_request() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let tx = tx.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer sk-she-fixture");
                tx.send((method, uri.to_string())).unwrap();
                Json(json!({"items":[],"next_cursor":null,"next_after":null,"next_before":null}))
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    for (args, expected) in [
        (&["project", "list"][..], "/instances/work/v1/projects"),
        (
            &["project", "show"],
            "/instances/work/v1/projects/ops/pickup",
        ),
        (
            &["issue", "show", "work/ops/42"],
            "/instances/work/v1/projects/ops/issues/42",
        ),
        (
            &["issue", "list", "--json"],
            "/instances/work/v1/projects/ops/issues",
        ),
        (
            &["issue", "label", "list", "42"],
            "/instances/work/v1/projects/ops/issues/42/labels",
        ),
        (
            &["issue", "comments", "42"],
            "/instances/work/v1/projects/ops/issues/42/comments",
        ),
        (
            &["issue", "comment-history", "42", "7"],
            "/instances/work/v1/projects/ops/issues/42/comments/7/history",
        ),
        (
            &["artifact", "list", "42", "--json"],
            "/instances/work/v1/projects/ops/issues/42/artifacts/names",
        ),
    ] {
        let mut cmd = cli();
        cmd.env("SHUNT_SERVER", &origin)
            .env("SHUNT_PROJECT", "work/ops")
            .env("SHUNT_API_KEY", "sk-she-fixture")
            .args(args);
        let output = bounded_output(cmd).await;
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(rx.try_recv().unwrap(), (Method::GET, expected.into()));
        assert!(rx.try_recv().is_err(), "{args:?} made an extra request");
    }
    let mut denied = cli();
    denied
        .env("SHUNT_SERVER", &origin)
        .env("SHUNT_PROJECT", "work/ops")
        .env("SHUNT_API_KEY", "sk-she-fixture")
        .args([
            "issue",
            "show",
            "42",
            "--run",
            "b79faaaf-b69b-4bab-b964-09dd70e8846e",
        ]);
    assert!(!bounded_output(denied).await.status.success());
    assert!(rx.try_recv().is_err());
    server.abort();
}

#[tokio::test]
async fn integration_instance_configuration_uses_one_request() {
    const WORKFLOW: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let root = tempfile::tempdir().unwrap();
    let policy_file = root.path().join("route.rego");
    let source = "package shunt.routing\ndestination := {\"kind\":\"any_user\"}";
    std::fs::write(&policy_file, source).unwrap();
    let policy_file = policy_file.to_str().unwrap();
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, bytes: axum::body::Bytes| {
                let tx = tx.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer sk-she-fixture");
                    tx.send((method, uri.to_string(), bytes)).unwrap();
                    Json(json!({"revision":4,"source":source,"items":[]}))
                }
            },
        );
        axum::serve(listener, app).await.unwrap();
    });
    for (args, method, target, payload) in [
        (
            &["workflow", "list"][..],
            Method::GET,
            "/v1/workflows".to_owned(),
            None,
        ),
        (
            &["workflow", "show", WORKFLOW],
            Method::GET,
            format!("/v1/workflows/{WORKFLOW}"),
            None,
        ),
        (
            &["routing", "show"],
            Method::GET,
            "/v1/policy".to_owned(),
            None,
        ),
        (
            &["routing", "set", policy_file, "--base-revision", "3"],
            Method::PUT,
            "/v1/policy".to_owned(),
            Some(json!({"base_revision":3,"source":source})),
        ),
    ] {
        let mut cmd = cli();
        cmd.env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", "sk-she-fixture")
            .args(["--instance", "work"])
            .args(args);
        let output = bounded_output(cmd).await;
        assert!(output.status.success(), "{args:?}: {output:?}");
        let (actual, uri, bytes) = rx.try_recv().unwrap();
        assert_eq!((actual, uri), (method, format!("/instances/work{target}")));
        if let Some(payload) = payload {
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), payload);
        } else {
            assert!(bytes.is_empty());
        }
        assert!(rx.try_recv().is_err());
    }
    let mut missing = cli();
    missing
        .env("SHUNT_SERVER", &origin)
        .env("SHUNT_API_KEY", "sk-she-fixture")
        .env("SHUNT_PROJECT", "work/ops")
        .args(["routing", "show"]);
    assert!(!bounded_output(missing).await.status.success());
    assert!(rx.try_recv().is_err());

    for (key, visible) in [
        ("sk-shu-owner", true),
        ("sk-she-integration", true),
        ("sk-shr-run", false),
    ] {
        let output = cli()
            .env("SHUNT_API_KEY", key)
            .arg("--help")
            .output()
            .unwrap();
        let help = String::from_utf8(output.stdout).unwrap();
        assert_eq!(help.contains("routing"), visible);
        assert_eq!(help.contains("List and manage workflows"), visible);
        assert_eq!(
            help.contains("Manage access for the configured integration"),
            key == "sk-shu-owner"
        );
    }
    server.abort();
}

#[tokio::test]
async fn delegated_graph_commands_use_one_qualified_request() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let tx = tx.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer sk-she-fixture");
                tx.send((method, uri.to_string())).unwrap();
                StatusCode::NO_CONTENT
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    for (args, method, path) in [
        (
            &["issue", "block", "work/ops/1", "work/docs/2"][..],
            Method::PUT,
            "/instances/work/v1/issues/2/blockers/1?dependent_project=docs&prerequisite_project=ops",
        ),
        (
            &["issue", "unblock", "work/ops/1", "work/docs/2"],
            Method::DELETE,
            "/instances/work/v1/issues/2/blockers/1?dependent_project=docs&prerequisite_project=ops",
        ),
        (
            &[
                "issue",
                "duplicate",
                "move",
                "work/ops/1",
                "work/ops/2",
                "work/ops/3",
            ],
            Method::POST,
            "/instances/work/v1/projects/ops/issues/1/duplicate",
        ),
        (
            &["issue", "park", "work/ops/1", "--base-version", "7"],
            Method::POST,
            "/instances/work/v1/projects/ops/issues/1/park",
        ),
        (
            &["issue", "resume", "work/ops/1", "--base-version", "8"],
            Method::POST,
            "/instances/work/v1/projects/ops/issues/1/resume",
        ),
    ] {
        let mut command = cli();
        command
            .env("SHUNT_SERVER", &origin)
            .env("SHUNT_API_KEY", "sk-she-fixture")
            .args(args);
        let output = bounded_output(command).await;
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(rx.try_recv().unwrap(), (method, path.to_owned()));
        assert!(rx.try_recv().is_err(), "{args:?} made an extra request");
    }
    let help = cli()
        .env("SHUNT_API_KEY", "sk-she-fixture")
        .args(["issue", "--help"])
        .output()
        .unwrap();
    let help = String::from_utf8(help.stdout).unwrap();
    for command in ["block", "unblock", "duplicate", "park", "resume"] {
        assert!(
            help.lines()
                .any(|line| line.split_whitespace().next() == Some(command)),
            "{help}"
        );
    }
    assert!(
        !help
            .lines()
            .any(|line| line.split_whitespace().next() == Some("revoke")),
        "{help}"
    );
    server.abort();
}

#[tokio::test]
async fn shared_run_and_usage_commands_send_one_qualified_request() {
    const KEY: &str = "sk-she-fixture-observer";
    const RUN: &str = "5dfad185-68e4-4a37-9ded-f2996f309838";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let sent = sent.clone();
            async move {
                assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
                assert_eq!(method, Method::GET);
                sent.send(uri.to_string()).unwrap();
                Json(json!({"ok":true}))
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    let base = "/instances/lab/v1/projects/ops/runs";
    let cases: &[(&[&str], &str)] = &[
        (&["agent", "list"], base),
        (
            &["agent", "list", "--cursor", "sample-cursor"],
            &format!("{base}?cursor=sample-cursor"),
        ),
        (&["agent", "history", RUN], &format!("{base}/{RUN}")),
        (&["usage", "show", RUN], &format!("{base}/{RUN}/usage")),
        (
            &["usage", "export", "--since", "1", "--until", "8"],
            &format!("{base}/usage?since=1&until=8"),
        ),
    ];
    for (i, (args, expected)) in cases.iter().enumerate() {
        let mut command = cli();
        command
            .env("SHUNT_API_KEY", KEY)
            .env("SHUNT_SERVER", &origin);
        if i % 2 == 0 {
            command.env("SHUNT_PROJECT", "lab/ops");
        } else {
            command
                .env("SHUNT_PROJECT", "other/unselected")
                .args(["--project", "lab/ops"]);
        }
        command.args(*args);
        assert_eq!(
            parse_report(bounded_output(command).await),
            json!({"ok":true})
        );
        assert_eq!(seen.try_recv().unwrap(), *expected);
        assert!(seen.try_recv().is_err());
    }
    let mut command = cli();
    command
        .env("SHUNT_API_KEY", KEY)
        .env("SHUNT_SERVER", &origin)
        .args(["agent", "list"]);
    let no_scope = bounded_output(command).await;
    assert!(!no_scope.status.success());
    assert!(
        String::from_utf8_lossy(&no_scope.stderr).contains("select a project as instance/project")
    );
    assert!(seen.try_recv().is_err());
    server.abort();
}
