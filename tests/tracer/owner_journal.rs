use super::blockers::new_issue;
use super::declarations::{install_agent_policy, launch_fixture};
use super::quarantine::stop;
use super::*;
use reqwest::{
    Method,
    blocking::{RequestBuilder, Response},
};

fn ok(response: Response) -> Value {
    response.error_for_status().unwrap().json().unwrap()
}

fn get(url: &str, key: &str) -> RequestBuilder {
    http().get(url).bearer_auth(key)
}

fn write(method: Method, url: &str, key: &str, body: &Value) -> Response {
    http()
        .request(method, url)
        .bearer_auth(key)
        .json(body)
        .send()
        .unwrap()
}

pub(super) fn journal_cli(url: &str, state: &str, verb: &str, args: &[&str]) -> Value {
    let output = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .env("SHUNT_PROJECT", "default")
        .args(["journal", verb, "--state", state])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn owner_and_agent_share_live_journal_and_restore_replays_only_committed_owner_intent() {
    let mut f = Fixture::new();
    let (server, url) = f.server("base guidance");
    install_agent_policy(&url);
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT.as_str();
    let route = format!("{url}/v1/projects/default/states/{state}/journal");
    let append_id = Uuid::new_v4();
    let entry = "operator journal entry";
    let first_body = json!({"request_id":append_id,"entry":entry});
    let file = f.root.path().join("journal-entry.txt");
    fs::write(&file, entry).unwrap();
    assert_eq!(journal_cli(&url, state, "show", &[])["version"], 0);
    let first = journal_cli(
        &url,
        state,
        "append",
        &[
            "--request-id",
            &append_id.to_string(),
            "--file",
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(first["version"], 1);
    assert_eq!(first["state_id"], state);

    new_issue(&url, "read the shared live journal");
    let (stream, agent) = launch_fixture(&url);
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let run_route = format!("{url}/v1/runs/{run}");
    write(
        Method::POST,
        &format!("{run_route}/start"),
        key,
        &json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let read_launch = || {
        ok(get(&format!("{run_route}/launch"), key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap())
    };
    let launch = read_launch();
    let agent_route = format!("{url}/v1/agents/{run}/journal");
    let read_agent = || {
        ok(get(&agent_route, key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap())
    };
    assert_eq!(read_agent()["body"], entry);
    assert_eq!(
        get(&agent_route, USER)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .status(),
        403
    );
    for wrong in [RUNNER, EXTERNAL, key] {
        for endpoint in [&route, &format!("{route}/versions")] {
            assert_eq!(get(endpoint, wrong).send().unwrap().status(), 403);
        }
        assert_eq!(
            get(&route, wrong)
                .query(&[("version", 1)])
                .send()
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            write(Method::POST, &route, wrong, &first_body).status(),
            403
        );
        assert_eq!(
            write(
                Method::PUT,
                &route,
                wrong,
                &json!({
                    "request_id":Uuid::new_v4(),"base_version":1,"body":"unauthorized"
                })
            )
            .status(),
            403
        );
    }
    for invalid in [Uuid::nil(), Uuid::new_v4()] {
        let invalid = format!("{url}/v1/projects/default/states/{invalid}/journal");
        assert_eq!(
            write(Method::POST, &invalid, USER, &first_body).status(),
            422
        );
        assert_eq!(
            write(
                Method::PUT,
                &invalid,
                USER,
                &json!({
                    "request_id":Uuid::new_v4(),"base_version":0,"body":"wrong state"
                })
            )
            .status(),
            422
        );
    }

    let agent_entry = "agent journal entry";
    let agent_id = Uuid::new_v4();
    let agent_append = |request_id, entry| {
        write(
            Method::POST,
            &agent_route,
            key,
            &json!({
                "execution_id":execution,"request_id":request_id,"entry":entry
            }),
        )
    };
    assert_eq!(agent_append(append_id, entry).status(), 409);
    let second = ok(agent_append(agent_id, agent_entry));
    assert_eq!(second["version"], 2);
    assert_eq!(ok(agent_append(agent_id, agent_entry)), second);
    assert_eq!(
        write(
            Method::POST,
            &route,
            USER,
            &json!({
                "request_id":agent_id,"entry":agent_entry
            })
        )
        .status(),
        409
    );
    assert_eq!(
        journal_cli(&url, state, "show", &[])["body"],
        format!("{entry}\n\n{agent_entry}")
    );
    assert_eq!(
        write(
            Method::PUT,
            &route,
            USER,
            &json!({
                "request_id":Uuid::new_v4(),"base_version":1,"body":"stale"
            })
        )
        .status(),
        409
    );

    let rewrite_id = Uuid::new_v4();
    let rewritten = "operator compacted history";
    fs::write(&file, rewritten).unwrap();
    let third_body = json!({"request_id":rewrite_id,"base_version":2,"body":rewritten});
    let third = journal_cli(
        &url,
        state,
        "rewrite",
        &[
            "--request-id",
            &rewrite_id.to_string(),
            "--base-version",
            "2",
            "--file",
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(third["version"], 3);
    assert!(
        third["activity_sequence"].as_i64().unwrap() > launch["activity_cutoff"].as_i64().unwrap()
    );
    assert_eq!(read_agent()["body"], rewritten);
    assert_eq!(read_launch(), launch);
    let historical = journal_cli(&url, state, "show", &["--version", "2"]);
    assert_eq!(historical["body"], format!("{entry}\n\n{agent_entry}"));
    assert_eq!(historical["actor"], run);
    let history = journal_cli(&url, state, "history", &[]);
    assert_eq!(history["through_version"], 3);
    assert_eq!(history["versions"][0]["actor"], "user");
    assert_eq!(history["versions"][1]["actor"], run);
    assert_eq!(history["versions"][2]["base_version"], 2);
    for text in [entry, agent_entry, rewritten] {
        assert!(!history.to_string().contains(text));
    }

    ok(write(
        Method::POST,
        &format!("{run_route}/finish"),
        key,
        &json!({
            "execution_id":execution,"report":{
                "process":{"status":"exited","code":0,"checkouts":[]},"usage":null
            }
        }),
    ));
    stop(&url, run, &execution.to_string());
    drop(stream);
    f.db = super::restore::restore_copy(&f, server).join("shunt.sqlite");
    let (_server, url) = f.server("base guidance");
    let route = format!("{url}/v1/projects/default/states/{state}/journal");
    assert_eq!(journal_cli(&url, state, "history", &[]), history);
    assert_eq!(
        journal_cli(&url, state, "show", &["--version", "2"]),
        historical
    );
    assert_eq!(journal_cli(&url, state, "show", &[])["body"], rewritten);
    assert_eq!(ok(write(Method::POST, &route, USER, &first_body)), first);
    assert_eq!(ok(write(Method::PUT, &route, USER, &third_body)), third);
    let fresh = json!({"request_id":Uuid::new_v4(),"base_version":3,"body":"after activation"});
    for (method, body) in [
        (
            Method::POST,
            json!({"request_id":Uuid::new_v4(),"entry":"held"}),
        ),
        (Method::PUT, fresh.clone()),
        (
            Method::POST,
            json!({"request_id":append_id,"entry":"changed intent"}),
        ),
    ] {
        assert_eq!(write(method, &route, USER, &body).status(), 409);
    }
    assert_eq!(journal_cli(&url, state, "history", &[]), history);
    let restore = format!("{url}/v1/restore");
    let hold = ok(get(&restore, USER).send().unwrap());
    ok(write(
        Method::POST,
        &restore,
        USER,
        &json!({
            "restore_id":hold["restore_id"],"original_fenced":true
        }),
    ));
    assert_eq!(ok(write(Method::PUT, &route, USER, &fresh))["version"], 4);
}

#[test]
fn owner_history_pages_are_state_bound_and_hold_a_version_cutoff() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT.as_str();
    let path = format!("{url}/v1/projects/default/states/{state}/journal");
    let append = || {
        ok(write(
            Method::POST,
            &path,
            USER,
            &json!({
                "request_id":Uuid::new_v4(),"entry":"private repeated entry"
            }),
        ))
    };
    for number in 1..=33 {
        assert_eq!(append()["version"], number);
    }
    let first = journal_cli(&url, state, "history", &[]);
    let versions = first["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 32);
    assert_eq!(versions[0]["version"], 1);
    assert_eq!(versions[31]["version"], 32);
    assert!(
        versions
            .iter()
            .all(|row| row.get("body").is_none() && row.get("appended_entry").is_none())
    );
    let cursor = first["next_cursor"].as_str().unwrap();
    assert_eq!(append()["version"], 34);
    let second = journal_cli(&url, state, "history", &["--cursor", cursor]);
    assert_eq!(second["through_version"], 33);
    assert_eq!(second["versions"].as_array().unwrap().len(), 1);
    assert_eq!(second["versions"][0]["version"], 33);
    assert!(second["next_cursor"].is_null());
    assert_eq!(
        journal_cli(&url, state, "history", &[])["through_version"],
        34
    );
    let wrong = shunt::workflow::WorkflowStateId::DONE.as_str();
    let wrong = format!("{url}/v1/projects/default/states/{wrong}/journal/versions");
    assert_eq!(
        get(&wrong, USER)
            .query(&[("cursor", cursor)])
            .send()
            .unwrap()
            .status(),
        422
    );
    let forged = format!(
        "{}:{state}:35:{}",
        first["project_id"].as_str().unwrap(),
        versions[31]["activity_sequence"]
    );
    assert_eq!(
        get(&format!("{path}/versions"), USER)
            .query(&[("cursor", forged)])
            .send()
            .unwrap()
            .status(),
        422
    );
}

#[test]
fn owner_journals_keep_shared_state_history_and_replay_in_the_selected_project() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT.as_str();
    let project = format!("{url}/v1/projects");
    let workflow = ok(get(&format!("{project}/default/pickup"), USER)
        .send()
        .unwrap());
    let create = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args([
            "project",
            "create",
            "ops",
            "--name",
            "Operations",
            "--workflow-id",
            workflow["default_workflow_id"].as_str().unwrap(),
            "--workflow-revision",
            &shunt::workflow::WORKFLOW_REVISION.to_string(),
        ])
        .output()
        .unwrap();
    assert!(create.status.success(), "{create:?}");

    let path =
        |url: &str, project: &str| format!("{url}/v1/projects/{project}/states/{state}/journal");
    let default = path(&url, "default");
    let ops = path(&url, "ops");
    for (id, route) in [("default", &default), ("ops", &ops)] {
        let live = ok(get(route, USER).send().unwrap());
        assert_eq!(live["project_id"], id);
        assert_eq!(live["version"], 0);
    }
    for invalid in ["missing", "auto", "Operations"] {
        assert_eq!(
            get(&path(&url, invalid), USER).send().unwrap().status(),
            404
        );
    }
    for key in [RUNNER, EXTERNAL] {
        assert_eq!(get(&ops, key).send().unwrap().status(), 403);
        assert_eq!(
            get(&format!("{ops}/versions"), key)
                .send()
                .unwrap()
                .status(),
            403
        );
        for (method, body) in [
            (
                Method::POST,
                json!({"request_id":Uuid::new_v4(),"entry":"not authorized"}),
            ),
            (
                Method::PUT,
                json!({"request_id":Uuid::new_v4(),"base_version":0,"body":"not authorized"}),
            ),
        ] {
            assert_eq!(write(method, &ops, key, &body).status(), 403);
        }
    }

    // Request IDs are scoped by project as well as state. Neither exact reads nor
    // history may pick the other project's data at the same version number.
    let append_id = Uuid::new_v4();
    let rewrite_id = Uuid::new_v4();
    let mut expected = Vec::new();
    for (project, route) in [("default", default), ("ops", ops)] {
        let entry = format!("{project} entry");
        let rewritten = format!("{project} replacement");
        let append = json!({"request_id":append_id,"entry":entry});
        let rewrite = json!({"request_id":rewrite_id,"base_version":1,"body":rewritten});
        let one = ok(write(Method::POST, &route, USER, &append));
        let two = ok(write(Method::PUT, &route, USER, &rewrite));
        assert_eq!(one["project_id"], project);
        assert_eq!(one["version"], 1);
        assert_eq!(two["project_id"], project);
        assert_eq!(two["version"], 2);
        let history = ok(get(&format!("{route}/versions"), USER).send().unwrap());
        assert_eq!(history["project_id"], project);
        assert_eq!(history["versions"].as_array().unwrap().len(), 2);
        assert_eq!(
            history["versions"][0]["activity_sequence"],
            one["activity_sequence"]
        );
        assert_eq!(
            history["versions"][1]["activity_sequence"],
            two["activity_sequence"]
        );
        assert_eq!(
            ok(get(&format!("{route}?version=1"), USER).send().unwrap())["body"],
            entry
        );
        assert_eq!(ok(get(&route, USER).send().unwrap())["body"], rewritten);
        expected.push((project, append, rewrite, one, two, history));
    }
    assert_ne!(
        expected[0].3["activity_sequence"],
        expected[1].3["activity_sequence"]
    );

    for (endpoint, field) in [("pickup", "paused"), ("archive", "archived")] {
        let body = json!({"base_revision":1,(field):true});
        write(
            Method::PUT,
            &format!("{project}/ops/{endpoint}"),
            USER,
            &body,
        )
        .error_for_status()
        .unwrap();
    }
    let fresh = json!({"request_id":Uuid::new_v4(),"entry":"new entry"});
    let ops = path(&url, "ops");
    let archived = write(Method::POST, &ops, USER, &fresh);
    assert_eq!(archived.status(), 409);
    assert_eq!(archived.text().unwrap(), "project is archived");
    assert_eq!(
        ok(write(Method::POST, &ops, USER, &expected[1].1)),
        expected[1].3
    );

    f.db = super::restore::restore_copy(&f, server).join("shunt.sqlite");
    let (_server, url) = f.server("");
    for (project, append, rewrite, one, two, history) in expected {
        let route = path(&url, project);
        assert_eq!(
            ok(get(&format!("{route}/versions"), USER).send().unwrap()),
            history
        );
        assert_eq!(
            ok(get(&format!("{route}?version=1"), USER).send().unwrap())["body"],
            append["entry"]
        );
        assert_eq!(
            ok(get(&route, USER).send().unwrap())["body"],
            rewrite["body"]
        );
        assert_eq!(ok(write(Method::POST, &route, USER, &append)), one);
        assert_eq!(ok(write(Method::PUT, &route, USER, &rewrite)), two);
        assert_eq!(write(Method::POST, &route, USER, &fresh).status(), 409);
    }
}
