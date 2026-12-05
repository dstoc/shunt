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
fn config_reports_clap_server_precedence_and_canonical_origin() {
    let default = report(cli().args(["config", "--json"]));
    assert_eq!(
        default["server"],
        json!({"origin":"http://127.0.0.1:3000","source":"default"})
    );
    let from_environment = report(
        cli()
            .env("SHUNT_SERVER", "http://127.0.0.2:8180/")
            .args(["config", "--json"]),
    );
    assert_eq!(
        from_environment["server"],
        json!({"origin":"http://127.0.0.2:8180","source":"SHUNT_SERVER"})
    );
    for args in [
        ["--server", "HTTP://[::1]:8181/", "config", "--json"],
        ["config", "--json", "--server", "HTTP://[::1]:8181/"],
    ] {
        let chosen = report(
            cli()
                .env("SHUNT_SERVER", "invalid overridden setting")
                .args(args),
        );
        assert_eq!(
            chosen["server"],
            json!({"origin":"http://[::1]:8181","source":"--server"})
        );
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
        config.args(["--server", endpoint, "config", "--json"]);
        let config = parse_report(bounded_output(config).await);
        assert_eq!(config["server"]["origin"], origin);

        let mut status = cli();
        status
            .env("SHUNT_USER_KEY", "fixture-only")
            .args(["--server", endpoint, "restore", "status"]);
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
                            .is_some_and(|value| value == "Bearer denied") =>
                    {
                        (StatusCode::FORBIDDEN, Json(json!({})))
                    }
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
            .env("SHUNT_USER_KEY", "fixture-only")
            .args(["--server", &origin]);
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
    for (selector, target) in [
        (None, "/v1/issues"),
        (Some("ops-7"), "/v1/projects/ops-7/issues"),
        (Some(NAME), "/v1/projects/ops-7/issues"),
    ] {
        for (operation, method) in [
            (&["issue", "list", "--json"][..], Method::GET),
            (&["issue", "create", "--task", "fixture"][..], Method::POST),
        ] {
            let mut request = owner();
            if let Some(selector) = selector {
                request.args(["--project", selector]);
            }
            request.args(operation);
            assert_eq!(
                parse_report(bounded_output(request).await),
                json!({"items":[],"next_cursor":null})
            );
            if let Some(selector) = selector {
                expect(&[(Method::GET, &catalog(selector)), (method, target)]);
            } else {
                expect(&[(method, target)]);
            }
        }
    }

    let reference = format!("{NAME}/42");
    let mut show = owner();
    show.args(["issue", "show", &reference]);
    parse_report(bounded_output(show).await);
    expect(&[
        (Method::GET, &catalog(NAME)),
        (Method::GET, "/v1/projects/ops-7/issues?number=42"),
        (Method::GET, &format!("/v1/projects/ops-7/issues/{ISSUE}")),
    ]);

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
        .env("SHUNT_USER_KEY", "denied")
        .args(["issue", "show", &reference]);
    let output = bounded_output(denied).await;
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("HTTP 403"));
    expect(&[(Method::GET, &catalog(NAME))]);

    let mut list_projects = owner();
    list_projects.args(["project", "list", "--after", "default"]);
    assert!(parse_report(bounded_output(list_projects).await)["items"].is_array());
    expect(&[(Method::GET, "/v1/projects?after=default")]);

    let mut create_project = owner();
    create_project.args([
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
    let mut command = cli();
    command
        .env("SHUNT_USER_KEY", "synthetic-owner-marker")
        .env("SHUNT_EXTERNAL_KEY", "")
        .env(
            "SHUNT_RUN_KEY",
            OsString::from_vec(b"synthetic-run-marker-\xff".to_vec()),
        )
        .env("SHUNT_SERVER_SEED", "synthetic-seed-marker")
        .args(["config", "--json", "--server", &endpoint]);
    let json = parse_report(bounded_output(command).await);
    assert_eq!(
        json,
        json!({
            "server":{"origin":endpoint,"source":"--server"},
            "keys":[
                {"name":"SHUNT_USER_KEY","present":true,"source":"environment"},
                {"name":"SHUNT_EXTERNAL_KEY","present":true,"source":"environment"},
                {"name":"SHUNT_RUN_KEY","present":true,"source":"environment"},
                {"name":"SHUNT_RUNNER_KEY","present":false,"source":null},
            ]
        })
    );
    let mut command = cli();
    command
        .env("SHUNT_RUNNER_KEY", "synthetic-runner-marker")
        .args(["config", "--server", &endpoint]);
    let output = bounded_output(command).await;
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "API origin {endpoint} (--server)\nSHUNT_USER_KEY unset\nSHUNT_EXTERNAL_KEY unset\nSHUNT_RUN_KEY unset\nSHUNT_RUNNER_KEY set (environment)\n"
        )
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
fn invalid_origins_fail_without_echoing_inputs_in_either_format() {
    for origin in [
        "synthetic-invalid-origin",
        "http://synthetic-user:synthetic-password@127.0.0.1:8180",
        "http://127.0.0.1:8180/?key=synthetic-query",
        "http://127.0.0.1:8180/synthetic-path",
        "http://127.0.0.1:8180/#synthetic-fragment",
        "https://synthetic-host.invalid",
    ] {
        let environment = cli()
            .env("SHUNT_SERVER", origin)
            .args(["config", "--json"])
            .output()
            .unwrap();
        let flag = cli().args(["config", "--server", origin]).output().unwrap();
        for (output, source) in [(environment, "SHUNT_SERVER"), (flag, "--server")] {
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains(&format!("invalid API origin from {source}"))
            );
            assert_no_marker(&output);
        }
    }
    let invalid_utf8 = OsString::from_vec(b"synthetic-invalid-utf8-\xff".to_vec());
    let environment = cli()
        .env("SHUNT_SERVER", &invalid_utf8)
        .arg("config")
        .output()
        .unwrap();
    let flag = cli()
        .args(["config", "--server"])
        .arg(invalid_utf8)
        .output()
        .unwrap();
    for output in [environment, flag] {
        assert!(!output.status.success());
        assert_no_marker(&output);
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
        assert!(help.contains("--server"));
        assert!(help.contains(expected));
        assert_no_marker(&output);
    }
}

#[test]
fn run_help_describes_each_verb_and_the_inputs_it_expects() {
    for (verb, description, input_help) in [
        (
            "inspect",
            "Show the task, current workflow, and blockers",
            "Live claim UUID within the run",
        ),
        (
            "take",
            "Take a workflow action on a live claim",
            "Exact action ID from run inspect",
        ),
        (
            "propose",
            "Propose a quarantined child issue",
            "Reuse this UUID when retrying the same proposal",
        ),
    ] {
        let output = cli().args(["run", verb, "--help"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(help.contains(description), "{help}");
        assert!(help.contains(input_help), "{help}");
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
            "workflow",
            "Show how to activate a backlog issue.",
            [
                "issue activate",
                "--evidence-version once per required gate",
            ],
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
        let output = cli().args(["issue", verb, "--help"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        assert_eq!(help.lines().next(), Some(summary));
        for detail in details {
            assert!(help.contains(detail), "{help}");
        }
    }
}
