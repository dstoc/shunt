use super::deployment::NamedInstance;
use super::integration_key::register_actor_with;
use super::owner_journal::named_journal;
use super::quarantine::stop;
use super::restore::stop_server;
use super::*;
use reqwest::blocking::{RequestBuilder, Response};

const ITEMS: &str = "/v1/projects/default/context/items";

fn ok(response: Response) -> Value {
    response.error_for_status().unwrap().json().unwrap()
}

fn get(route: &str, key: &str) -> RequestBuilder {
    http().get(route).bearer_auth(key)
}

fn prompt(scope: Value, body: &str) -> Value {
    json!({"scope":scope,"position":0,"name":"operator guide","payload":{"kind":"prompt","body":body}})
}

fn put(route: &str, key: &str, base: i64, item: &Value) -> Response {
    http()
        .put(route)
        .bearer_auth(key)
        .json(&json!({"base_revision":base,"item":item}))
        .send()
        .unwrap()
}

fn delete(route: &str, key: &str, base: i64) -> Response {
    http()
        .delete(route)
        .bearer_auth(key)
        .query(&[("base_revision", base)])
        .send()
        .unwrap()
}

fn context_cli(instance: &NamedInstance, args: &[&str]) -> Value {
    super::deployment::success(
        instance
            .cli()
            .env("SHUNT_PROJECT", "work/default")
            .arg("context")
            .args(args),
    )
}

fn start(url: &str, run: &str, key: &str, execution: Uuid) {
    http()
        .post(format!("{url}/v1/runs/{run}/start"))
        .bearer_auth(key)
        .json(&json!({"execution_id":execution}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

fn launch(url: &str, run: &str, key: &str, execution: Uuid) -> Value {
    ok(get(&format!("{url}/v1/runs/{run}/launch"), key)
        .query(&[("execution_id", execution)])
        .send()
        .unwrap())
}

fn agent_journal(url: &str, run: &str, key: &str, execution: Uuid) -> Value {
    ok(get(&format!("{url}/v1/agents/{run}/journal"), key)
        .query(&[("execution_id", execution)])
        .send()
        .unwrap())
}

fn finish(url: &str, run: &str, key: &str, execution: Uuid) {
    ok(http()
        .post(format!("{url}/v1/runs/{run}/finish"))
        .bearer_auth(key)
        .json(&json!({"execution_id":execution,"report":{
            "process":{"status":"exited","code":0,"checkouts":[]},"usage":null
        }}))
        .send()
        .unwrap());
    stop(url, run, &execution.to_string());
}

#[test]
fn repository_admission_rechecks_the_winner_and_does_not_hold_the_store() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let declared = root.path().join("declared");
    let revision = fixture_repository(&declared);
    let gate = root.path();
    let git = gate.join("git");
    fs::write(gate.join("repository"), declared.to_str().unwrap()).unwrap();
    fs::write(
        &git,
        r#"#!/bin/sh
root=${0%/*}
if [ "$PWD" = "$(cat "$root/repository")" ] &&
   [ "$3" = rev-parse ] && [ "$4" = --is-bare-repository ]; then
    for gate in first second; do
        if mkdir "$root/$gate" 2>/dev/null; then
            tries=0
            while [ ! -e "$root/$gate/release" ]; do
                tries=$((tries + 1))
                [ "$tries" -lt 200 ] || exit 1
                sleep 0.01
            done
            [ ! -e "$root/$gate/fail" ] || exit 1
            break
        fi
    done
fi
exec /usr/bin/git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
    let (server, instance) = NamedInstance::start_with(root.path(), "work", |cmd| {
        cmd.env("PATH", format!("{}:/usr/bin:/bin", gate.display()));
    });
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    instance.issue(&["create", "--title", "run with a blocked local lookup"]);
    let (stream, offer) = instance.launch_default_agent();
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let item = Uuid::new_v4();
    let context = format!("{url}{ITEMS}/{item}");
    let declaration = |directory| {
        json!({
            "scope":{"scope":"project","project_id":"default"},"position":0,"name":"repository",
            "payload":{"kind":"repository","source":declared,"reference":"main","checkout_dir":directory}
        })
    };
    ok(put(&context, owner, 0, &declaration("first")));
    let start = move |url: &str, key: &str, execution: Uuid| {
        http()
            .post(format!("{url}/v1/runs/{run}/start"))
            .bearer_auth(key)
            .json(&json!({"execution_id":execution}))
            .send()
            .unwrap()
            .status()
    };
    let start_background = || {
        let (url, run, key) = (origin.to_owned(), run.to_owned(), key.to_owned());
        thread::spawn(move || {
            http()
                .post(format!("{url}/v1/runs/{run}/start"))
                .bearer_auth(key)
                .json(&json!({"execution_id":execution}))
                .send()
                .unwrap()
                .status()
        })
    };
    let delayed = start_background();
    wait_until(|| gate.join("first").is_dir());
    let owner_read = get(&format!("{url}/v1/projects/default/pickup"), owner)
        .timeout(Duration::from_secs(1))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(owner_read.json::<Value>().unwrap()["project_id"], "default");
    let updated = ok(put(&context, owner, 1, &declaration("second")));
    fs::write(gate.join("first/release"), "").unwrap();
    assert_eq!(delayed.join().unwrap(), 409);
    assert!(instance.history(run)["admitted_at"].is_null());

    fs::remove_dir_all(gate.join("first")).unwrap();
    let delayed = start_background();
    wait_until(|| gate.join("first").is_dir());
    let other = start_background();
    wait_until(|| gate.join("second").is_dir());
    let unrelated = ok(put(
        &format!("{url}{ITEMS}/{}", Uuid::new_v4()),
        owner,
        0,
        &prompt(json!({"scope":"global"}), "updated while Git is pending"),
    ));
    fs::write(gate.join("second/release"), "").unwrap();
    assert_eq!(other.join().unwrap(), 204);
    // The first lookup fails after the other request has already committed.
    fs::write(gate.join("first/fail"), "").unwrap();
    fs::write(gate.join("first/release"), "").unwrap();
    assert_eq!(delayed.join().unwrap(), 204);
    assert_eq!(start(origin, key, Uuid::new_v4()), 403);
    let history = instance.history(run);
    assert_eq!(history["repositories"][0]["checkout_dir"], "second");
    assert_eq!(
        history["repositories"][0]["source"]["revision"],
        updated["revision"]
    );
    assert_eq!(history["activity_cutoff"], unrelated["activity_sequence"]);
    assert_eq!(history["repositories"][0]["repository"]["commit"], revision);

    drop(stream);
    activity::stop_activity_server(server);
    let starts: i64 = Connection::open(instance.database())
        .unwrap()
        .query_row(
            "SELECT count(*) FROM activity WHERE kind='agent_started' AND run_id=?",
            [run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(starts, 1);
}

#[test]
fn zero_or_one_checkout_starts_from_the_same_workspace_root() {
    use super::blockers::run_executor;

    for has_repository in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (_server, instance) = NamedInstance::start(root.path(), "work");
        instance.configure_fixed_runner();
        let repo = root.path().join("repo");
        let revision = fixture_repository(&repo);
        let url = &instance.url;
        let origin = &instance.origin;
        if has_repository {
            let route = format!("{url}{ITEMS}/{}", Uuid::new_v4());
            ok(put(
                &route,
                &instance.owner,
                0,
                &json!({
                    "scope":{"scope":"project","project_id":"default"},
                    "position":0,"name":"source",
                    "payload":{"kind":"repository","source":repo,"reference":"main","checkout_dir":"source"}
                }),
            ));
        }
        instance.issue(&["create", "--title", "verify clean workspace root"]);
        let (stream, offer) = instance.launch_default_agent();
        let run = offer["run_id"].as_str().unwrap();
        let script = if has_repository {
            r#"cat >/dev/null
            test ! -e .git
            test "$(cat source/fixture)" = "committed fixture"
            echo workspace-root-ok"#
        } else {
            r#"cat >/dev/null
            test -z "$(ls -A .)"
            echo workspace-root-ok"#
        };
        let mut executor = run_executor(origin, &offer, script, &[]);
        let execution = executor.execution_id();
        assert!(executor.wait_for_exit().success());
        let history = instance.history(run);
        let expected = if has_repository {
            json!([{"checkout_dir":"source","commit":revision}])
        } else {
            json!([])
        };
        assert_eq!(
            history["settlement"]["process"],
            json!({"status":"exited","code":0,"checkouts":expected})
        );
        assert_eq!(history["logs"][0]["text"], "workspace-root-ok\n");
        stop(origin, run, &execution);
        drop(stream);
    }
}

#[test]
fn declared_local_repository_runs_at_frozen_commit_and_survives_held_restore() {
    use super::blockers::run_executor;

    let root = tempfile::tempdir().unwrap();
    let declared = root.path().join("declared");
    let second_repo = root.path().join("second-repo");
    fixture_repository(&declared);
    fixture_repository(&second_repo);
    let git = |repo: &Path, args: &[&str]| {
        let output = Command::new("git")
            .current_dir(repo)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let commit_marker = |repo: &Path, marker: &str| {
        fs::write(repo.join("fixture"), marker).unwrap();
        git(repo, &["add", "fixture"]);
        git(repo, &["commit", "-m", marker]);
        git(repo, &["rev-parse", "HEAD"])
    };
    let commit = commit_marker(&declared, "declared repository");
    let second_commit = commit_marker(&second_repo, "second repository");
    assert_ne!(commit, second_commit);
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    instance.issue(&["create", "--title", "exercise declared repository checkout"]);
    let (stream, offer) = instance.launch_default_agent();
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let item = Uuid::new_v4().to_string();
    let route = format!("{url}{ITEMS}/{item}");
    let repository = |source: &str, reference: &str, name: &str| {
        json!({"scope":{"scope":"project","project_id":"default"},"position":0,"name":name,
               "payload":{"kind":"repository","source":source,"reference":reference,"checkout_dir":"work/repo"}})
    };
    let source = declared.to_str().unwrap();
    let alternate = format!("{url}{ITEMS}/{}", Uuid::new_v4());
    let refused = || {
        let response = http()
            .post(format!("{origin}/v1/runs/{run}/start"))
            .bearer_auth(key)
            .json(&json!({"execution_id":Uuid::new_v4()}))
            .send()
            .unwrap();
        assert_eq!(response.status(), 409);
        assert!(instance.history(run)["admitted_at"].is_null());
    };
    ok(put(
        &route,
        owner,
        0,
        &repository("https://example.invalid/repo", "main", "main"),
    ));
    refused();
    ok(put(
        &route,
        owner,
        1,
        &repository(source, "missing", "main"),
    ));
    refused();
    let receipt = ok(put(&route, owner, 2, &repository(source, "main", "main")));
    let mut other = repository(second_repo.to_str().unwrap(), "main", "second");
    other["payload"]["checkout_dir"] = json!("work/repo/overlap");
    ok(put(&alternate, owner, 0, &other));
    refused();
    other["payload"]["checkout_dir"] = json!("second");
    other["payload"]["reference"] = json!("missing-second-ref");
    ok(put(&alternate, owner, 1, &other));
    refused();
    other["payload"]["reference"] = json!("main");
    ok(put(&alternate, owner, 2, &other));

    let ready = root.path().join("checkout-ready");
    let release = root.path().join("checkout-release");
    let mut executor = run_executor(
        origin,
        &offer,
        r#"
        cat >/dev/null
        test ! -e .git
        test "$(cat work/repo/fixture)" = "declared repository"
        test "$(cat second/fixture)" = "second repository"
        touch "$1"
        for n in $(seq 1 1000); do
            if test -f "$2"; then echo scoped-checkout-ok; exit 0; fi
            sleep .01
        done
        exit 3
        "#,
        &[&ready, &release],
    );
    let execution = executor.execution_id().parse().unwrap();
    wait_until(|| ready.exists());
    let frozen = launch(origin, run, key, execution);
    assert_eq!(
        frozen["launch"]["repositories"][0]["repository"]["path"],
        source
    );
    assert_eq!(
        frozen["launch"]["repositories"][0]["repository"]["revision"],
        "main"
    );
    assert_eq!(
        frozen["launch"]["repositories"][0]["repository"]["commit"],
        commit
    );
    assert_eq!(
        frozen["launch"]["repositories"][0]["checkout_dir"],
        "work/repo"
    );
    assert_eq!(
        frozen["launch"]["repositories"][0]["source"]["item_id"],
        item
    );
    assert_eq!(
        frozen["launch"]["repositories"][0]["source"]["revision"],
        receipt["revision"]
    );

    assert_eq!(
        frozen["launch"]["repositories"][1]["checkout_dir"],
        "second"
    );
    assert_eq!(
        frozen["launch"]["repositories"][1]["repository"]["commit"],
        second_commit
    );

    let later_commit = commit_marker(&declared, "later branch tip");
    assert_ne!(later_commit, commit);
    let later = ok(put(
        &route,
        owner,
        3,
        &repository(source, &later_commit, "main"),
    ));
    delete(&route, owner, 4).error_for_status().unwrap();
    start(origin, run, key, execution);
    assert_eq!(launch(origin, run, key, execution), frozen);

    let report = |process: Value| json!({"execution_id":execution,"report":{"process":process,"usage":null}});
    let send_finish = |body: &Value| {
        http()
            .post(format!("{origin}/v1/runs/{run}/finish"))
            .bearer_auth(key)
            .json(body)
            .send()
            .unwrap()
    };
    let wrong_checkout = report(json!({"status":"exited","code":0,"checkouts":[
        {"checkout_dir":"work/repo","commit":later_commit},
        {"checkout_dir":"second","commit":second_commit}
    ]}));
    assert_eq!(send_finish(&wrong_checkout).status(), 422);
    assert!(instance.history(run)["settlement"].is_null());
    fs::write(release, "").unwrap();
    assert!(executor.wait_for_exit().success());
    let history = instance.history(run);
    assert_eq!(history["settlement"]["process"]["code"], 0);
    assert_eq!(
        history["settlement"]["process"]["checkouts"],
        json!([
            {"checkout_dir":"work/repo","commit":commit},
            {"checkout_dir":"second","commit":second_commit}
        ])
    );
    assert_eq!(history["logs"][0]["text"], "scoped-checkout-ok\n");
    let exact_finish = report(history["settlement"]["process"].clone());
    assert_eq!(ok(send_finish(&exact_finish)), history["settlement"]);
    assert_eq!(send_finish(&wrong_checkout).status(), 403);
    stop(origin, run, &execution.to_string());
    assert_eq!(
        fs::read_to_string(declared.join("fixture")).unwrap(),
        "later branch tip"
    );
    drop(stream);
    let recovery_item = format!("{url}{ITEMS}/{}", Uuid::new_v4());
    ok(put(
        &recovery_item,
        owner,
        0,
        &repository(source, &later_commit, "main"),
    ));
    let (second_stream, second) = instance.launch_default_agent();
    let second_run = second["run_id"].as_str().unwrap();
    let second_key = second["run_key"].as_str().unwrap();
    let second_execution = Uuid::new_v4();
    start(origin, second_run, second_key, second_execution);
    let setup_failure = json!({"execution_id":second_execution,"report":{
        "process":{"status":"launch_failed","error":"synthetic checkout failure","checkouts":[]},"usage":null
    }});
    let report_failure = || {
        ok(http()
            .post(format!("{origin}/v1/runs/{second_run}/finish"))
            .bearer_auth(second_key)
            .json(&setup_failure)
            .send()
            .unwrap())
    };
    let failure_receipt = report_failure();
    assert_eq!(failure_receipt["outcome"], "launch_failed");
    assert_eq!(report_failure(), failure_receipt);
    stop(origin, second_run, &second_execution.to_string());
    drop(second_stream);
    fs::rename(&declared, root.path().join("unavailable")).unwrap();

    stop_server(server);
    let snapshot = super::named_backup::Snapshot::new(root.path(), &instance).unwrap();
    let destination = root.path().join("restored");
    snapshot.verify_and_restore(&destination);
    let (_server, restored) = NamedInstance::open(destination, "work", instance.owner);
    let history = restored.history(run);
    assert_eq!(history["repositories"], frozen["launch"]["repositories"]);
    assert_eq!(history["launch_context"], frozen["context"]);
    let restore = format!("{}/v1/restore", restored.url);
    assert!(ok(get(&restore, &restored.owner).send().unwrap())["restore_id"].is_string());

    let mut future = frozen["launch"].clone();
    future["repositories"][0]["repository"]["revision"] = json!(later_commit);
    future["repositories"][0]["repository"]["commit"] = json!(later_commit);
    future["repositories"][0]["source"]["revision"] = later["revision"].clone();
    future["repositories"][0]["source"]["activity_sequence"] = later["activity_sequence"].clone();
    for (sql, argument, error) in [
        (
            "UPDATE runs SET launch=json_remove(launch,'$.repositories[0]'),
                 finish=json_remove(finish,'$.process.checkouts[0]'),
                 receipt=json_remove(receipt,'$.process.checkouts[0]') WHERE id=?1 AND ?2 IS NULL",
            rusqlite::types::Value::Null,
            "inconsistent frozen repository context",
        ),
        (
            "UPDATE runs SET launch=?2,agent_activity_cutoff=(
                SELECT activity_sequence FROM context_item_versions
                WHERE item_id=json_extract(?2,'$.repositories[0].source.item_id')
                  AND revision=json_extract(?2,'$.repositories[0].source.revision')
             ), finish=json_set(finish,'$.process.checkouts[0].commit',json_extract(?2,'$.repositories[0].repository.commit')),
                receipt=json_set(receipt,'$.process.checkouts[0].commit',json_extract(?2,'$.repositories[0].repository.commit'))
             WHERE id=?1",
            rusqlite::types::Value::Text(future.to_string()),
            "inconsistent frozen repository activity cutoff",
        ),
        (
            "UPDATE runs SET finish=json_set(finish,'$.process.checkouts[0].commit',?2),
                 receipt=json_set(receipt,'$.process.checkouts[0].commit',?2) WHERE id=?1",
            rusqlite::types::Value::Text(later_commit.clone()),
            "reported checkouts differ from frozen repositories",
        ),
    ] {
        snapshot.reject_with(sql, rusqlite::params![run, argument], error,
            &root.path().join("invalid-repository-restore")).unwrap();
    }
}

#[test]
fn owner_context_cli_controls_future_launches_and_preserves_history_under_restore_hold() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    let state = shunt::workflow::WorkflowStateId::IMPLEMENT;
    let scope = json!({"scope":"project_state","project_id":"default","state_id":state});
    let file = root.path().join("context.json");
    let journal_file = root.path().join("journal.txt");
    let item = Uuid::new_v4().to_string();
    let route = format!("{url}{ITEMS}/{item}");
    let collection = format!("{url}{ITEMS}");
    let first_body = "private operator instructions A";
    let second_body = "private operator instructions B";
    let first_item = prompt(scope.clone(), first_body);
    fs::write(&file, first_item.to_string()).unwrap();
    let receipt = context_cli(
        &instance,
        &[
            "put",
            &item,
            "--base-revision",
            "0",
            "--file",
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(receipt["revision"], 1);
    assert_eq!(receipt["scope"], scope);
    let help = command()
        .env("SHUNT_API_KEY", owner)
        .args(["context", "put", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success(), "{help:?}");
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("JSON Input (--file)"));
    assert!(help.contains("Unknown fields are rejected."));
    assert_eq!(
        help.lines()
            .filter_map(|line| line
                .strip_prefix("type ")?
                .split_once(" =")
                .map(|(name, _)| name))
            .collect::<Vec<_>>(),
        [
            "Item",
            "ContextPayload",
            "ContextScope",
            "EnvSpec",
            "PromptSpec",
            "RepositorySpec",
            "SkillFile",
            "SkillSpec",
            "ContextRevisionReceipt",
            "ContextKind",
        ]
    );
    assert!(help.contains(r#""scope": "project_state""#));
    assert!(help.contains(r#""kind": "prompt""#));
    assert!(help.contains(r#"| { "kind": "skill" } & SkillSpec"#));
    assert!(
        help.lines()
            .filter(|line| line.starts_with("  | "))
            .all(|line| line.len() <= 96)
    );
    let first = context_cli(&instance, &["show", &item]);
    assert_eq!(first["payload"]["body"], first_body);
    assert_eq!(first["payload"]["required"], true);
    let page = context_cli(&instance, &["list"]);
    assert_eq!(page["items"], json!([receipt]));
    assert!(!page.to_string().contains(first_body));

    for invalid in [
        json!({"scope":"project","project_id":"unconfigured"}),
        json!({"scope":"global_state","state_id":Uuid::new_v4()}),
        json!({"scope":"global_state","state_id":Uuid::nil()}),
    ] {
        assert_eq!(
            put(&route, owner, 1, &prompt(invalid, "invalid")).status(),
            422
        );
    }
    assert_eq!(context_cli(&instance, &["show", &item]), first);
    let malformed = http()
        .put(&route)
        .bearer_auth(owner)
        .json(
            &json!({"base_revision":1,"item":{"scope":scope,"position":0,"name":"guide",
            "payload":{"kind":first_body,"body":"invalid"}}}),
        )
        .send()
        .unwrap();
    assert_eq!(malformed.status(), 422);
    assert!(!malformed.text().unwrap().contains(first_body));

    instance.write_prompt(Uuid::new_v4(), 0, "baseline");
    instance.issue(&["create", "--title", "observe the scoped owner prompt"]);
    let (stream, agent) = instance.launch_default_agent();
    let run = agent["run_id"].as_str().unwrap();
    let key = agent["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    start(origin, run, key, execution);
    let frozen = launch(origin, run, key, execution);
    assert_eq!(
        frozen["context"]["instructions"],
        format!("baseline\n\n{first_body}")
    );
    for wrong in [RUNNER, integration.as_str(), key] {
        assert_eq!(get(&collection, wrong).send().unwrap().status(), 403);
        assert_eq!(
            get(&route, wrong)
                .query(&[("revision", 1)])
                .send()
                .unwrap()
                .status(),
            403
        );
        assert_eq!(put(&route, wrong, 1, &first_item).status(), 403);
        assert_eq!(delete(&route, wrong, 1).status(), 403);
    }

    let second_item = prompt(scope, second_body);
    fs::write(&file, second_item.to_string()).unwrap();
    let second = context_cli(
        &instance,
        &[
            "put",
            &item,
            "--base-revision",
            "1",
            "--file",
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(second["revision"], 2);
    assert_eq!(put(&route, owner, 1, &first_item).status(), 409);
    assert_eq!(delete(&route, owner, 1).status(), 409);
    assert_eq!(
        context_cli(&instance, &["show", &item, "--revision", "1"]),
        first
    );
    assert_eq!(
        context_cli(&instance, &["show", &item])["payload"]["body"],
        second_body
    );
    assert_eq!(launch(origin, run, key, execution), frozen);
    let first_journal = "journal entry after first launch";
    fs::write(&journal_file, first_journal).unwrap();
    let first_journal_req = Uuid::new_v4().to_string();
    let first_append = named_journal(
        &instance,
        state.as_str(),
        "append",
        &[
            "--request-id",
            &first_journal_req,
            "--file",
            journal_file.to_str().unwrap(),
        ],
    );
    assert_eq!(first_append["version"], 1);
    assert!(
        first_append["activity_sequence"].as_i64().unwrap()
            > frozen["activity_cutoff"].as_i64().unwrap()
    );
    let live = agent_journal(origin, run, key, execution);
    assert_eq!(live["version"], 1);
    assert_eq!(live["activity_sequence"], first_append["activity_sequence"]);
    assert_eq!(live["body"], first_journal);
    let after_journal = launch(origin, run, key, execution);
    assert_eq!(after_journal, frozen);
    assert_eq!(after_journal["activity_cutoff"], frozen["activity_cutoff"]);
    assert_eq!(
        after_journal["context"]["activity_sequence"],
        frozen["activity_cutoff"]
    );
    finish(origin, run, key, execution);
    drop(stream);

    let (stream, next) = instance.launch_default_agent();
    let run = next["run_id"].as_str().unwrap();
    let key = next["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    start(origin, run, key, execution);
    let newer = launch(origin, run, key, execution);
    assert_eq!(
        newer["context"]["instructions"],
        format!("baseline\n\n{second_body}")
    );
    assert!(
        newer["activity_cutoff"].as_i64().unwrap() > frozen["activity_cutoff"].as_i64().unwrap()
    );
    assert_eq!(
        agent_journal(origin, run, key, execution)["body"],
        first_journal
    );
    let second_journal = "journal entry after second launch";
    fs::write(&journal_file, second_journal).unwrap();
    let second_journal_req = Uuid::new_v4().to_string();
    let second_append = named_journal(
        &instance,
        state.as_str(),
        "append",
        &[
            "--request-id",
            &second_journal_req,
            "--file",
            journal_file.to_str().unwrap(),
        ],
    );
    assert_eq!(second_append["version"], 2);
    assert!(
        second_append["activity_sequence"].as_i64().unwrap()
            > newer["activity_cutoff"].as_i64().unwrap()
    );
    let live = agent_journal(origin, run, key, execution);
    assert_eq!(live["version"], 2);
    assert_eq!(
        live["activity_sequence"],
        second_append["activity_sequence"]
    );
    assert_eq!(live["body"], format!("{first_journal}\n\n{second_journal}"));
    let after_journal = launch(origin, run, key, execution);
    assert_eq!(after_journal, newer);
    assert_eq!(after_journal["activity_cutoff"], newer["activity_cutoff"]);
    assert_eq!(
        after_journal["context"]["activity_sequence"],
        newer["activity_cutoff"]
    );
    finish(origin, run, key, execution);
    drop(stream);
    stop_server(server);
    let restored_path = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored_path);
    let (server, instance) = NamedInstance::open(restored_path, "work", instance.owner);
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let restored = format!("{url}{ITEMS}/{item}");
    assert_eq!(
        context_cli(&instance, &["show", &item, "--revision", "1"]),
        first
    );
    assert_eq!(
        context_cli(&instance, &["show", &item])["payload"]["body"],
        second_body
    );
    assert_eq!(put(&restored, owner, 2, &first_item).status(), 409);
    assert_eq!(delete(&restored, owner, 2).status(), 409);
    let status = format!("{url}/v1/restore");
    let hold = ok(get(&status, owner).send().unwrap());
    ok(http()
        .post(status)
        .bearer_auth(owner)
        .json(&json!({"restore_id":hold["restore_id"],"original_fenced":true}))
        .send()
        .unwrap());
    let deleted = context_cli(&instance, &["delete", &item, "--base-revision", "2"]);
    assert_eq!(deleted["revision"], 3);
    assert_eq!(deleted["deleted"], true);
    let current = context_cli(&instance, &["show", &item]);
    assert_eq!(current["revision"], 3);
    assert!(current["payload"].is_null());
    assert_eq!(
        context_cli(&instance, &["show", &item, "--revision", "1"]),
        first
    );
    let (stream, after) = instance.launch_default_agent();
    let run = after["run_id"].as_str().unwrap();
    let key = after["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    start(origin, run, key, execution);
    assert_eq!(
        launch(origin, run, key, execution)["context"]["instructions"],
        "baseline"
    );
    finish(origin, run, key, execution);

    drop(stream);
    stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
    let events = db
        .prepare(
            "SELECT a.kind,a.actor,a.issue_id FROM context_item_versions v
         JOIN activity a ON a.sequence=v.activity_sequence
         WHERE v.item_id=? ORDER BY v.revision",
        )
        .unwrap()
        .query_map([&item], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        events,
        [
            ("context_item_updated".into(), "user".into(), None),
            ("context_item_updated".into(), "user".into(), None),
            ("context_item_deleted".into(), "user".into(), None),
        ]
    );
}

#[test]
fn owner_context_metadata_pages_share_a_revision_cutoff() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let list = format!("{url}{ITEMS}");
    let route = |number| format!("{list}/{}", Uuid::from_u128(number));
    let item = prompt(json!({"scope":"global"}), "private context body");
    for number in 1..=33 {
        assert_eq!(put(&route(number), owner, 0, &item).status(), 200);
    }
    let page = ok(get(&list, owner).send().unwrap());
    let cursor = page["next_cursor"].as_str().unwrap();
    let entries = page["items"].as_array().unwrap();
    assert_eq!(entries.len(), 32);
    for (index, entry) in entries.iter().enumerate() {
        assert_eq!(entry["item_id"], json!(Uuid::from_u128(index as u128 + 1)));
        assert!(entry.get("payload").is_none());
    }

    assert_eq!(delete(&route(33), owner, 1).status(), 200);
    assert_eq!(put(&route(34), owner, 0, &item).status(), 200);
    let continued = ok(get(&list, owner)
        .query(&[("cursor", cursor)])
        .send()
        .unwrap());
    assert!(continued["next_cursor"].is_null());
    let remaining = continued["items"].as_array().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["item_id"], json!(Uuid::from_u128(33)));
    assert_eq!(remaining[0]["revision"], 1);
    assert_eq!(remaining[0]["deleted"], false);
    let fresh = ok(get(&list, owner).send().unwrap());
    let after = fresh["next_cursor"].as_str().unwrap();
    let fresh = ok(get(&list, owner)
        .query(&[("cursor", after)])
        .send()
        .unwrap());
    assert_eq!(fresh["items"].as_array().unwrap().len(), 2);
    assert_eq!(fresh["items"][0]["deleted"], true);
    assert_eq!(fresh["items"][1]["item_id"], json!(Uuid::from_u128(34)));
    for cursor in [
        "".into(),
        "invalid".into(),
        format!("9999:{}", Uuid::from_u128(32)),
    ] {
        assert_eq!(
            get(&list, owner)
                .query(&[("cursor", cursor)])
                .send()
                .unwrap()
                .status(),
            422
        );
    }
}

#[test]
fn context_put_accepts_the_typed_skill_maximum_and_enforces_its_wire_limit() {
    use shunt::context::{MAX_PATH_BYTES, SKILL_MAX_FILES, SKILL_MAX_TOTAL_BYTES};

    const EXISTING_JSON_LIMIT: usize = 512 * 1024;
    const CONTEXT_JSON_LIMIT: usize = 800 * 1024;
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = &instance.owner;
    let item = Uuid::new_v4().to_string();
    let route = format!("{url}{ITEMS}/{item}");
    let scope = json!({
        "scope":"project_state","project_id":"default",
        "state_id":shunt::workflow::WorkflowStateId::IMPLEMENT
    });
    let files: Vec<_> = (0..SKILL_MAX_FILES)
        .map(|index| {
            let path = format!("{index:02}{}", "a".repeat(MAX_PATH_BYTES - 2));
            let content = "\u{1}".repeat(SKILL_MAX_TOTAL_BYTES / SKILL_MAX_FILES - MAX_PATH_BYTES);
            json!({"path":path,"content":content})
        })
        .collect();
    let mut contents = json!({
        "scope":scope,"position":i64::MIN,"name":"s".repeat(64),
        "payload":{"kind":"skill","files":files}
    });
    let path = root.path().join("large-skill.json");
    let encoded = serde_json::to_vec(&contents).unwrap();
    assert!(encoded.len() > EXISTING_JSON_LIMIT);
    fs::write(&path, encoded).unwrap();
    let cli = |args: &[&str]| {
        super::deployment::success(
            instance
                .cli()
                .env("SHUNT_PROJECT", "work/default")
                .arg("context")
                .args(args),
        )
    };
    let receipt = cli(&[
        "put",
        &item,
        "--base-revision",
        "0",
        "--file",
        path.to_str().unwrap(),
    ]);
    assert_eq!(receipt["revision"], 1);
    assert_eq!(cli(&["show", &item])["payload"], contents["payload"]);

    contents["position"] = json!(i64::MAX);
    let mut body = serde_json::to_vec(&json!({"base_revision":1,"item":contents})).unwrap();
    assert!((EXISTING_JSON_LIMIT..CONTEXT_JSON_LIMIT).contains(&body.len()));
    body.resize(CONTEXT_JSON_LIMIT, b' ');
    let send = |body| {
        http()
            .put(&route)
            .bearer_auth(owner)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .unwrap()
    };

    body.push(b' ');
    assert_eq!(send(body.clone()).status(), 413);
    assert_eq!(cli(&["show", &item])["revision"], 1);
    body.pop();
    assert_eq!(ok(send(body))["revision"], 2);

    let unchanged_limit = http()
        .put(format!("{url}/v1/prompts/{item}"))
        .bearer_auth(owner)
        .header("Content-Type", "application/json")
        .body(format!("[{}]", " ".repeat(EXISTING_JSON_LIMIT)))
        .send()
        .unwrap();
    assert_eq!(unchanged_limit.status(), 413);
}
