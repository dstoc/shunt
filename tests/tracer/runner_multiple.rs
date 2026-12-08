use super::declarations::{claim_fixture, connect_work, generation, replace};
use super::deployment::NamedInstance;
use super::restore::stop_server;
use super::*;
use reqwest::{StatusCode, blocking::Response};

fn post(url: &str, key: &str, body: Value) -> Response {
    http()
        .post(url)
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

fn received(response: Response) -> Value {
    response.error_for_status().unwrap().json().unwrap()
}

// The two runners are testing independent work, not a second launch for work
// the first runner can already claim.
fn peer_work(instance: &NamedInstance, title: &str) {
    let scope = instance.default_scope();
    let projects = format!("{}/v1/projects", instance.url);
    received(post(
        &projects,
        &instance.owner,
        json!({
            "id":"peer", "name":"Peer", "workflow_id":scope.workflow,
            "workflow_revision":shunt::workflow::WORKFLOW_REVISION,
        }),
    ));
    let pairs = format!("{projects}/peer/states/{}/agent-pairs", scope.state);
    received(
        http()
            .put(pairs)
            .bearer_auth(&instance.owner)
            .json(&json!({"base_revision":0,"pairs":[shunt::protocol::FIXED_CHOICE]}))
            .send()
            .unwrap(),
    );
    received(post(
        &format!("{projects}/peer/issues"),
        &instance.owner,
        json!({"title":title,"request_id":Uuid::new_v4()}),
    ));
}

#[test]
fn distinct_runner_streams_and_stop_holds_survive_restore() {
    const NAME: &str = "second runner";
    let second_key = format!("sk-shn-{}", "72".repeat(32));
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = instance.origin.as_str();
    instance.configure_fixed_runner();
    let runners = || format!("{url}/v1/runners");
    let existing: Value = http()
        .get(runners())
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let first_id = existing[0]["id"].as_str().unwrap().to_owned();
    let enroll = json!({"name": NAME,"bearer":second_key});
    let added = received(post(&runners(), &instance.owner, enroll.clone()));
    let second_id = added["id"].as_str().unwrap().to_owned();
    assert_ne!(first_id, second_id);
    assert_eq!(
        received(post(&runners(), &instance.owner, enroll.clone())),
        added
    );
    assert_eq!(
        post(
            &runners(),
            &instance.owner,
            json!({"name":"another runner","bearer":second_key})
        )
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(
            &runners(),
            &instance.owner,
            json!({"name":"fixture runner","bearer":second_key})
        )
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        http()
            .get(runners())
            .bearer_auth(RUNNER)
            .send()
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    for n in 0..2 {
        instance.issue(&["create", "--title", &format!("independent runner work {n}")]);
    }
    peer_work(&instance, "independent runner work 2");
    let declaration = instance.default_declaration();
    let mut peer_declaration = declaration.clone();
    peer_declaration["enabled_agents"][0]["project_id"] = json!("peer");
    let open = |url: &str, key: &str, declaration: &Value| {
        BufReader::new(
            connect_work(url, key, declaration, WAIT)
                .error_for_status()
                .unwrap(),
        )
    };
    let mut first = open(url, RUNNER, &declaration);
    let first_generation = generation(first.get_ref());
    let mut second = open(url, &second_key, &peer_declaration);
    let second_generation = generation(second.get_ref());
    let obsolete_offer = frame(&mut first);
    let second_offer = frame(&mut second);
    assert_eq!(second_offer["project_id"], "peer");
    assert_ne!(first_generation, second_generation);
    let mut replacement = open(url, RUNNER, &declaration);
    let first_offer = frame(&mut replacement);
    assert_eq!(first_offer["project_id"], "default");
    let first_generation = generation(replacement.get_ref());

    let reserve = |key: &str, offer: Value| {
        post(
            &format!("{url}/v1/agent-launches"),
            key,
            json!({"request":Uuid::new_v4(),"available":offer}),
        )
    };
    assert_eq!(
        reserve(&second_key, first_offer.clone()).status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let mut decl2 = peer_declaration.clone();
    decl2["sequence"] = json!(2);
    assert_eq!(replace(url, &second_key, first_generation, &decl2), 409);
    assert_eq!(replace(url, &second_key, second_generation, &decl2), 204);

    assert_eq!(
        reserve(RUNNER, obsolete_offer).status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let first_run = received(reserve(RUNNER, first_offer));
    let second_run = received(reserve(&second_key, second_offer));
    let first_run_id = first_run["run_id"].as_str().unwrap();
    let second_run_id = second_run["run_id"].as_str().unwrap();
    let start = |assignment: &Value| {
        let run = assignment["run_id"].as_str().unwrap();
        let key = assignment["run_key"].as_str().unwrap();
        let execution = Uuid::new_v4();
        assert_eq!(
            post(
                &format!("{url}/v1/runs/{run}/start"),
                key,
                json!({"execution_id":execution})
            )
            .status(),
            204
        );
        (execution, claim_fixture(url, run, key, execution))
    };
    let (first_execution, first_claim) = start(&first_run);
    let (second_execution, second_claim) = start(&second_run);
    assert_ne!(first_claim, second_claim);
    assert_eq!(instance.history(first_run_id)["runner"], first_id);
    assert_eq!(instance.history(second_run_id)["runner"], second_id);

    let setting = received(
        http()
            .put(format!("{url}/v1/runners/{first_id}/pickup"))
            .bearer_auth(&instance.owner)
            .json(&json!({"base_revision":1,"paused":true}))
            .send()
            .unwrap(),
    );
    assert_eq!(setting, json!({"paused":true,"revision":2}));
    let other = received(
        http()
            .get(format!("{url}/v1/runners/{second_id}/pickup"))
            .bearer_auth(&instance.owner)
            .send()
            .unwrap(),
    );
    assert_eq!(
        other,
        json!({"paused":false,"revision":1,"backoff_until":null})
    );
    let holds = |url: &str, key: &str| {
        received(
            http()
                .get(format!("{url}/v1/runner/holds"))
                .bearer_auth(key)
                .send()
                .unwrap(),
        )
    };
    assert_eq!(holds(url, RUNNER), json!([first_run_id]));
    assert_eq!(holds(url, &second_key), json!([second_run_id]));
    drop(first);
    drop(replacement);
    drop(second);

    stop_server(server);
    let restored = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored);
    let receipt: Value =
        serde_json::from_slice(&fs::read(restored.join("restore-manifest.json")).unwrap()).unwrap();
    let hold = receipt["instances"]["work"]["restore"]["restore_id"]
        .as_str()
        .unwrap();
    let (_server, instance) = NamedInstance::open(restored, "work", instance.owner);
    let url = instance.origin.as_str();
    assert_eq!(
        received(post(&format!("{url}/v1/runners"), &instance.owner, enroll)),
        added
    );
    assert_eq!(holds(url, RUNNER), json!([first_run_id]));
    assert_eq!(holds(url, &second_key), json!([second_run_id]));
    let stop = |run: &str, key: &str, execution_id| {
        post(
            &format!("{url}/v1/runs/{run}/ownership"),
            key,
            json!({"execution_id":execution_id,"observation":"stopped"}),
        )
    };
    let activate = || {
        post(
            &format!("{}/v1/restore", instance.url),
            &instance.owner,
            json!({"restore_id":hold,"original_fenced":true}),
        )
    };
    assert_eq!(
        stop(first_run_id, &second_key, first_execution).status(),
        404
    );
    stop(first_run_id, RUNNER, second_execution)
        .error_for_status()
        .unwrap();
    assert_eq!(holds(url, RUNNER), json!([first_run_id]));
    assert_eq!(activate().status(), 409);
    stop(first_run_id, RUNNER, first_execution)
        .error_for_status()
        .unwrap();
    assert_eq!(holds(url, RUNNER), json!([]));
    assert_eq!(holds(url, &second_key), json!([second_run_id]));
    assert_eq!(activate().status(), 409);
    stop(second_run_id, &second_key, second_execution)
        .error_for_status()
        .unwrap();
    assert_eq!(received(activate()), json!({"restore_id":null}));
    assert_eq!(holds(url, &second_key), json!([]));
    assert_eq!(
        received(
            http()
                .get(format!("{url}/v1/runners/{first_id}/pickup"))
                .bearer_auth(&instance.owner)
                .send()
                .unwrap()
        ),
        json!({"paused":true,"revision":2,"backoff_until":null})
    );
}

#[cfg(target_os = "linux")]
#[test]
fn two_local_daemons_hold_and_finish_work_at_the_same_time() {
    use rustix::process::{Pid, Signal, kill_process_group};
    use std::os::unix::process::CommandExt;

    struct Daemon(Process);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = kill_process_group(Pid::from_child(&self.0.0), Signal::KILL);
        }
    }

    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = instance.origin.as_str();
    instance.configure_fixed_runner();
    let a_id = received(
        http()
            .get(format!("{url}/v1/runners"))
            .bearer_auth(&instance.owner)
            .send()
            .unwrap(),
    )[0]["id"]
        .clone();
    let b_key = format!("sk-shn-{}", "73".repeat(32));
    let b_id = received(post(
        &format!("{url}/v1/runners"),
        &instance.owner,
        json!({"name":"independent fixture","bearer":b_key}),
    ))["id"]
        .clone();
    instance.issue(&["create", "--title", "first daemon"]);
    peer_work(&instance, "second daemon");

    let launch = |key: &str, project: &str, marker: &Path, release: &Path| {
        let script = r#"
            cat >/dev/null
            candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce '.[0]')
            "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
            printf '%s\n' "$SHUNT_AGENT_RUN" > "$1.tmp"
            mv "$1.tmp" "$1"
            while test ! -e "$2"; do sleep 0.02; done
            issue=$(printf '%s' "$candidate" | jq -er .issue)
            version=$(printf '%s' "$candidate" | jq -er .version)
            "$SHUNT_AGENT_CLI" issue transition "$issue" complete --base-version "$version" --workflow-revision 2 >/dev/null
        "#;
        Daemon(Process(
            runner_command(url)
                .env("SHUNT_API_KEY", key)
                .args(["--enable-agent", project])
                .process_group(0)
                .args(["--", "/bin/sh", "-ec", script, "fixture"])
                .arg(marker)
                .arg(release)
                .spawn()
                .unwrap(),
        ))
    };
    let root = root.path();
    let a_marker = root.join("a-live");
    let a_release = root.join("a-release");
    let b_marker = root.join("b-live");
    let b_release = root.join("b-release");
    let _a = launch(RUNNER, "work/default", &a_marker, &a_release);
    wait_until_named("first daemon claims work", || a_marker.exists());
    let _b = launch(&b_key, "work/peer", &b_marker, &b_release);
    wait_until_named("second daemon independently claims work", || {
        b_marker.exists()
    });
    let a_run = fs::read_to_string(a_marker).unwrap().trim().to_owned();
    let b_run = fs::read_to_string(b_marker).unwrap().trim().to_owned();
    let a = instance.history(&a_run);
    let b = instance.history(&b_run);
    assert_eq!(a["runner"], a_id);
    assert_eq!(b["runner"], b_id);
    assert_ne!(a["claims"][0]["issue_id"], b["claims"][0]["issue_id"]);
    assert!(a["claims"][0]["outcome"].is_null() && b["claims"][0]["outcome"].is_null());
    fs::write(a_release, "").unwrap();
    wait_until_named("first daemon verifies its stop", || {
        instance.history(&a_run)["stop_pending"] == false
    });
    assert_eq!(instance.history(&b_run), b);
    fs::write(b_release, "").unwrap();
    wait_until_named("second daemon verifies its stop", || {
        instance.history(&b_run)["stop_pending"] == false
    });
}
