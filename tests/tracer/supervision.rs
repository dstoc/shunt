use super::*;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

use super::blockers::named_new_issue;
use super::deployment::NamedInstance;
use super::restore::stop_server;

const CLAIM: &str = r#"
    cat >/dev/null
    if test -e "$1"; then index=-1; else index=0; fi
    candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce --argjson index "$index" '.[$index]')
    "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
    issue=$(printf '%s' "$candidate" | jq -er .issue)
    version=$(printf '%s' "$candidate" | jq -er .version)
    complete() {
        "$SHUNT_AGENT_CLI" issue transition "$issue" complete --base-version "$version" --workflow-revision 2 >/dev/null
    }
    printf '%s\n' "$SHUNT_AGENT_RUN" > "$1.$index.tmp"
    mv "$1.$index.tmp" "$1.$index"
"#;

fn agent_runner(instance: &NamedInstance, shell: &str, paths: &[&Path]) -> Process {
    instance.run_command(&instance.origin, &format!("{CLAIM}\n{shell}"), paths)
}

fn run_id(marker: &Path, index: i32) -> String {
    let path = marker.with_extension(index.to_string());
    wait_until(|| path.exists());
    fs::read_to_string(path).unwrap().trim().to_owned()
}

fn holds(url: &str) -> Value {
    http()
        .get(format!("{url}/v1/runner/holds"))
        .bearer_auth(RUNNER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

fn settled(instance: &NamedInstance, run: &str) -> bool {
    let view = instance.history(run);
    view["settlement"].is_object() && view["stop_pending"] == false
}

#[test]
fn runner_reaps_the_executor_tree_after_executor_death() {
    let root = TempDir::new().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let markers = root.path().join("pids");
    let mut unrelated = Process(Command::new("/bin/sleep").arg("60").spawn().unwrap());
    let runner = agent_runner(
        &instance,
        r#"
        sleep 60 &
        printf '%s %s %s\n' "$PPID" "$$" "$!" > "$1"
        wait
    "#,
        &[&markers],
    );
    instance.issue(&["create", "--title", "observe local stop"]);
    wait_until(|| fs::read_to_string(&markers).is_ok_and(|s| s.split_whitespace().count() == 3));
    let ids: Vec<i32> = fs::read_to_string(&markers)
        .unwrap()
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    let executor = Pid::from_raw(ids[0]).unwrap();
    let handle = pidfd_open(executor, PidfdFlags::empty()).unwrap();
    let status = fs::read_to_string(format!("/proc/{executor}/status")).unwrap();
    assert!(
        status
            .lines()
            .any(|line| line == format!("PPid:\t{}", runner.0.id()))
    );
    pidfd_send_signal(handle, Signal::KILL).unwrap();

    wait_until(|| {
        ids.iter()
            .all(|pid| !PathBuf::from(format!("/proc/{pid}")).exists())
    });
    assert!(unrelated.0.try_wait().unwrap().is_none());
}

#[test]
fn next_command_starts_after_orphan_from_successful_command_is_reaped() {
    let root = TempDir::new().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let marker = root.path().join("orphan");
    let _runner = agent_runner(
        &instance,
        r#"
        if test -e "$1"; then
            test ! -e "/proc/$(cat "$1")" && echo workspace-clear
        else
            sleep 60 </dev/null >/dev/null 2>&1 &
            echo "$!" > "$1"
        fi
        complete
    "#,
        &[&marker],
    );
    instance.issue(&["create", "--title", "background child"]);
    let first_run = run_id(&marker, 0);
    instance.issue(&["create", "--title", "next command"]);
    let second_run = run_id(&marker, -1);
    wait_until(|| settled(&instance, &second_run));
    assert_eq!(
        instance.history(&first_run)["settlement"]["process"]["code"],
        0
    );
    let run = instance.history(&second_run);
    assert_eq!(run["settlement"]["process"]["code"], 0);
    assert_eq!(run["logs"][0]["text"], "workspace-clear\n");
}

#[test]
fn verified_stop_releases_capacity_after_interruption() {
    let root = TempDir::new().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let markers = root.path().join("first-execution");
    let first_capture = root.path().join("first-capture");
    let untouched = root.path().join("other-usage.json");
    let execution_record = root.path().join("execution");
    let release_next = root.path().join("release-next");
    fs::write(&untouched, r#"{"input_tokens":123}"#).unwrap();
    let issues =
        ["first claim", "second claim", "third claim"].map(|task| named_new_issue(&instance, task));
    let show = |id: &str| instance.issue(&["show", id]);
    wait_until_named("all issues routed before runner startup", || {
        issues.iter().all(|id| show(id)["route"]["kind"] == "agent")
    });
    let runner = agent_runner(
        &instance,
        r#"
        if test ! -e "$1"; then
            queue=$("$SHUNT_AGENT_CLI" issue queue | jq -ce 'select(length == 2)')
            candidates=$(printf '%s' "$queue" | jq -ce '.[]')
            while IFS= read -r pending; do
                "$SHUNT_AGENT_CLI" issue claim --candidate "$pending" >/dev/null
            done <<EOF
$candidates
EOF
            printf '%s' '{"input_tokens":81}' > "$SHUNT_USAGE_FILE"
            printf '%s
' "$SHUNT_USAGE_FILE" > "$2"
            printf '%s\n' "$SHUNT_AGENT_EXECUTION" "$SHUNT_API_KEY" > "$4"
            sleep 60 &
            printf '%s %s %s\n' "$PPID" "$$" "$!" > "$1"
            wait
        else
            while read executor harness child; do
                test ! -e "/proc/$harness"
                test ! -e "/proc/$child"
            done < "$1"
            prior=$(cat "$2")
            prior_dir=$(dirname -- "$prior")
            test ! -e "$prior_dir"
            test ! -e "$(dirname -- "$prior_dir")"
            test "$SHUNT_USAGE_FILE" != "$prior"
            test ! -e "$SHUNT_USAGE_FILE"
            test -s "$3"
            for attempt in $(seq 1 600); do
                if test -e "$5"; then break; fi
                sleep 0.05
            done
            test -e "$5"
            echo recovered-slot
            complete
        fi
    "#,
        &[
            &markers,
            &first_capture,
            &untouched,
            &execution_record,
            &release_next,
        ],
    );
    wait_until(|| fs::read_to_string(&markers).is_ok_and(|s| s.split_whitespace().count() == 3));
    let first_run = run_id(&markers, 0);
    let live = instance.history(&first_run);
    assert_eq!(live["claims"].as_array().unwrap().len(), issues.len());
    assert!(live["settlement"].is_null());
    for id in &issues {
        let issue = show(id);
        assert_eq!(issue["claim"]["run_id"], first_run);
        assert_eq!(issue["strikes"], 0);
    }
    let next_id = named_new_issue(&instance, "take released capacity");
    wait_until_named("next issue routed while the slot is occupied", || {
        show(&next_id)["route"]["kind"] == "agent"
    });
    assert!(show(&next_id)["claim"].is_null());
    let ids: Vec<i32> = fs::read_to_string(&markers)
        .unwrap()
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    let capture_path = PathBuf::from(fs::read_to_string(&first_capture).unwrap().trim());
    assert_eq!(
        fs::read_to_string(&capture_path).unwrap(),
        r#"{"input_tokens":81}"#
    );
    let executor = Pid::from_raw(ids[0]).unwrap();
    let handle = pidfd_open(executor, PidfdFlags::empty()).unwrap();
    assert!(
        fs::read_to_string(format!("/proc/{executor}/status"))
            .unwrap()
            .lines()
            .any(|line| line == format!("PPid:\t{}", runner.0.id()))
    );
    pidfd_send_signal(handle, Signal::KILL).unwrap();

    let second_run = run_id(&markers, -1);
    assert_eq!(show(&next_id)["claim"]["run_id"], second_run);
    // Keep the stalled issues from being claimed again after the successor exits.
    instance.set_policy(
        2,
        r#"package shunt.routing
            destination := {"kind":"external_actor","actor":"tracer"}"#,
    );
    fs::write(release_next, "").unwrap();
    wait_until(|| settled(&instance, &second_run));
    let first = instance.history(&first_run);
    assert_eq!(first["recovery"], "interrupted");
    assert_eq!(first["stop_pending"], false);
    assert!(first["settlement"]["process"].is_null());
    assert!(
        !capture_path.parent().unwrap().exists(),
        "retained capture at {capture_path:?}"
    );
    let runner_capture = capture_path.parent().unwrap().parent().unwrap();
    assert!(
        runner_capture
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(&format!("shunt-usage-{first_run}-"))
    );
    assert!(!runner_capture.exists());
    assert_eq!(
        fs::read_to_string(untouched).unwrap(),
        r#"{"input_tokens":123}"#
    );
    let second = instance.history(&second_run);
    assert_eq!(second["claims"][0]["issue_id"], next_id);
    assert_eq!(second["logs"][0]["text"], "recovered-slot\n");
    assert_eq!(second["settlement"]["process"]["code"], 0);
    assert!(second["settlement"]["usage"].is_null());
    assert!(first["settlement"]["usage"].is_null());
    let claims = first["claims"].as_array().unwrap();
    assert_eq!(claims.len(), issues.len());
    for id in &issues {
        let claim = claims
            .iter()
            .find(|claim| claim["issue_id"] == *id)
            .unwrap();
        assert_eq!(claim["outcome"], "stalled");
        let issue = show(id);
        assert_eq!(issue["strikes"], 1);
        assert!(issue["claim"].is_null());
    }
    let execution_record = fs::read_to_string(execution_record).unwrap();
    let [execution, key] = execution_record.lines().collect::<Vec<_>>()[..] else {
        panic!("missing execution credential fixture");
    };
    assert_eq!(
        http()
            .get(format!("{}/v1/runs/{first_run}/launch", instance.origin))
            .query(&[("execution_id", execution)])
            .bearer_auth(key)
            .send()
            .unwrap()
            .status(),
        403
    );
    super::quarantine::stop(&instance.origin, &first_run, execution);
    assert_eq!(instance.history(&first_run), first);
    for id in &issues {
        assert_eq!(show(id)["strikes"], 1);
    }
    drop(runner);
    stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
    let count: usize = db
        .query_row(
            "SELECT count(*) FROM activity WHERE run_id=? AND kind='run_finished'",
            [&first_run],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    let mut events = db
        .prepare(
            "SELECT issue_id,claim_id FROM activity
             WHERE run_id=? AND kind='claim_stalled'",
        )
        .unwrap()
        .query_map([&first_run], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    events.sort_unstable();
    let mut expected: Vec<_> = claims
        .iter()
        .map(|claim| {
            (
                claim["issue_id"].as_str().unwrap().to_owned(),
                claim["id"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    expected.sort_unstable();
    assert_eq!(events, expected);
}

#[test]
fn finished_executor_keeps_server_slot_until_daemon_proves_stop() {
    let root = TempDir::new().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let marker = root.path().join("orphan");
    let gate = root.path().join("release");
    let runner = agent_runner(
        &instance,
        r#"
        if test ! -e "$1"; then
            sleep 60 </dev/null >/dev/null 2>&1 &
            echo "$!" > "$1"
            while test ! -e "$2"; do sleep 0.02; done
        else
            test ! -e "/proc/$(cat "$1")" && echo next-issue
        fi
        complete
    "#,
        &[&marker, &gate],
    );
    instance.issue(&["create", "--title", "pause supervisor"]);
    let first_run = run_id(&marker, 0);
    wait_until(|| fs::read_to_string(&marker).is_ok_and(|s| s.trim().parse::<u32>().is_ok()));
    let handle = pidfd_open(Pid::from_child(&runner.0), PidfdFlags::empty()).unwrap();
    pidfd_send_signal(&handle, Signal::STOP).unwrap();
    wait_until(|| {
        fs::read_to_string(format!("/proc/{}/status", runner.0.id()))
            .unwrap()
            .lines()
            .any(|l| l.starts_with("State:\tT"))
    });
    fs::write(&gate, "").unwrap();
    wait_until(|| instance.history(&first_run)["settlement"].is_object());
    let queued = instance.issue(&["create", "--title", "hold reservation"]);
    let queued_id = queued["issue_id"].as_str().unwrap();
    assert_eq!(instance.history(&first_run)["stop_pending"], true);
    assert_eq!(holds(&instance.origin), json!([first_run]));
    let orphan = fs::read_to_string(&marker).unwrap();
    assert!(PathBuf::from(format!("/proc/{}", orphan.trim())).exists());
    let v = instance.issue(&["show", queued_id]);
    assert!(v["claim"].is_null());
    assert!(!marker.with_extension("-1").exists());
    pidfd_send_signal(handle, Signal::CONT).unwrap();
    let next_run = run_id(&marker, -1);
    wait_until(|| settled(&instance, &next_run));
    assert_eq!(instance.history(&first_run)["stop_pending"], false);
    assert_eq!(holds(&instance.origin), json!([]));
    assert_eq!(
        instance.history(&next_run)["logs"][0]["text"],
        "next-issue\n"
    );
}

#[test]
fn replacement_daemon_releases_settled_hold_without_claiming_verified_stop() {
    use super::declarations::connect_work;

    let root = TempDir::new().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let active = root.path().join("active");
    let release = root.path().join("release");
    let runner = agent_runner(
        &instance,
        r#"
        touch "$1"
        while test ! -e "$2"; do sleep 0.02; done
        echo retained-finish
        complete
    "#,
        &[&active, &release],
    );
    instance.issue(&["create", "--title", "lose daemon"]);
    let run = run_id(&active, 0);
    wait_until(|| active.exists());
    drop(runner);
    fs::write(&release, "").unwrap();
    wait_until(|| instance.history(&run)["settlement"].is_object());
    let mut original = instance.history(&run);
    assert_eq!(original["stop_pending"], true);
    let (server, instance) = instance.restart(server);
    assert_eq!(holds(&instance.origin), json!([run]));
    // Reading holds or trying to open an invalid declaration must not release it.
    let mut invalid = instance.default_declaration();
    invalid["sequence"] = json!(0);
    assert!(
        !connect_work(&instance.origin, RUNNER, &invalid, WAIT)
            .status()
            .is_success()
    );
    assert_eq!(holds(&instance.origin), json!([run]));
    let ordinary_reconnect = instance.default_availability();
    assert_eq!(holds(&instance.origin), json!([run]));
    drop(ordinary_reconnect);

    instance.issue(&["create", "--title", "use recovered capacity"]);
    let next = root.path().join("replacement");
    let replacement = agent_runner(&instance, r#"touch "$1"; complete"#, &[&next]);
    let fresh_run = run_id(&next, 0);
    wait_until(|| settled(&instance, &fresh_run));
    assert_eq!(holds(&instance.origin), json!([]));
    original["stop_pending"] = json!(false);
    assert_eq!(instance.history(&run), original);
    let settled =
        super::deployment::success(instance.instance_cli().args(["agent", "list", "--settled"]));
    assert_eq!(
        settled["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["run_id"] == run)
            .count(),
        1
    );
    drop(replacement);
    stop_server(server);
    let db = Connection::open(instance.database()).unwrap();
    let outcomes: Vec<String> = db
        .prepare("SELECT kind FROM activity WHERE run_id=? AND kind IN ('local_stop_assumed','local_stop_verified')")
        .unwrap()
        .query_map([&run], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(outcomes, ["local_stop_assumed"]);
    drop(db);
    // The new audit row is valid lifecycle evidence for maintenance and restore.
    let snapshot = super::named_backup::Snapshot::new(root.path(), &instance).unwrap();
    snapshot.verify_and_restore(&root.path().join("restored"));
}

#[test]
fn startup_recovery_keeps_an_active_execution_charged() {
    let root = TempDir::new().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    instance.issue(&["create", "--title", "live run"]);
    let (_original, assignment) = instance.launch_default_agent();
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    super::quarantine::post(
        &format!("{}/v1/runs/{run}/start", instance.origin),
        key,
        json!({"execution_id": Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap();
    let result = super::quarantine::post(
        &format!("{}/v1/runner/holds", instance.origin),
        RUNNER,
        Value::Null,
    )
    .error_for_status()
    .unwrap()
    .json::<Value>()
    .unwrap();
    assert_eq!(result, json!([run]));
    assert_eq!(holds(&instance.origin), json!([run]));
    let history = instance.history(run);
    assert_eq!(history["stop_pending"], true);
    assert!(history["settlement"].is_null());
}

#[test]
fn two_local_profiles_share_capacity_but_not_stop_confirmation() {
    two_local_profiles(Failure::None);
}

#[test]
fn lost_supervisor_reaps_adopted_work_without_stopping_its_sibling() {
    two_local_profiles(Failure::Supervisor);
}

#[test]
fn surviving_supervisors_reconcile_their_runs_when_the_parent_dies() {
    two_local_profiles(Failure::Parent);
}

enum Failure {
    None,
    Supervisor,
    Parent,
}

fn two_local_profiles(failure: Failure) {
    use std::os::unix::process::CommandExt;

    // An assertion failure must not leave the two disposable harnesses running.
    struct Group(Process);
    impl Drop for Group {
        fn drop(&mut self) {
            let _ = rustix::process::kill_process_group(Pid::from_child(&self.0.0), Signal::KILL);
        }
    }

    let root = TempDir::new().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    instance.set_policy(
        2,
        r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"fixture-a","effort":"high"}]} if input.issue.task == "parallel issue 1"
destination := {"kind":"agent","pairs":[{"model":"fixture-b","effort":"low"}]} if input.issue.task == "parallel issue 2"
destination := {"kind":"agent","pairs":[{"model":"fixture-a","effort":"high"},{"model":"fixture-b","effort":"low"}]} if input.issue.task == "parallel issue 3"
"#,
    );
    let issues: Vec<_> = (1..=3)
        .map(|n| named_new_issue(&instance, &format!("parallel issue {n}")))
        .collect();
    let root = root.path();
    let claim_one = r#"
        model=$(jq -er .launch.model)
        # The siblings may observe the same initial queue. A lost claim race
        # only discards that candidate, not the process or its slot.
        while :; do
            candidates=$("$SHUNT_AGENT_CLI" issue queue | jq -c '.[]')
            while IFS= read -r candidate; do
                if test -n "$candidate" &&
                    "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null 2>&1; then
                    break 2
                fi
            done <<EOF
$candidates
EOF
            sleep 0.02
        done
        issue=$(printf '%s' "$candidate" | jq -er .issue)
        version=$(printf '%s' "$candidate" | jq -er .version)
        marker="$1/$model-$SHUNT_AGENT_RUN"
        printf '%s %s %s %s\n' "$SHUNT_AGENT_RUN" "$SHUNT_AGENT_EXECUTION" "$issue" "$$" > "$marker.tmp"
        mv "$marker.tmp" "$marker.ready"
        while test ! -e "$1/release-$model"; do sleep 0.02; done
        "$SHUNT_AGENT_CLI" issue transition "$issue" complete --base-version "$version" --workflow-revision 2 >/dev/null
    "#;

    let command = [
        "/bin/sh",
        "-ec",
        claim_one,
        "fixture",
        root.to_str().unwrap(),
    ];
    let profiles = [
        RunnerFixtureProfile {
            name: "a",
            slots: 1,
            harness: "local-command",
            scopes: &["work/default"],
            pairs: &[("fixture-a", "high")],
            command: &command,
        },
        RunnerFixtureProfile {
            name: "b",
            slots: 1,
            harness: "local-command",
            scopes: &["work/default"],
            pairs: &[("fixture-b", "low")],
            command: &command,
        },
    ];
    let runner = Group(Process(
        runner_config_command(root, &instance.origin, 2, &profiles)
            .process_group(0)
            .spawn()
            .unwrap(),
    ));
    let marks = |profile: &str| -> Vec<Vec<String>> {
        fs::read_dir(root)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(profile) && n.ends_with(".ready"))
            })
            .map(|e| {
                fs::read_to_string(e.path())
                    .unwrap()
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect()
            })
            .collect()
    };
    wait_until_named("both profiles claimed separate issues", || {
        marks("fixture-a-").len() == 1 && marks("fixture-b-").len() == 1
    });
    let first = marks("fixture-a-").remove(0);
    let second = marks("fixture-b-").remove(0);
    assert_ne!(first[2], second[2]);
    let waiting = issues
        .iter()
        .find(|id| **id != first[2] && **id != second[2])
        .unwrap();
    assert!(instance.issue(&["show", waiting])["claim"].is_null());
    match failure {
        Failure::Supervisor => {
            let parent = |pid: &str| -> String {
                fs::read_to_string(format!("/proc/{pid}/status"))
                    .unwrap()
                    .lines()
                    .find_map(|line| line.strip_prefix("PPid:"))
                    .unwrap()
                    .trim()
                    .into()
            };
            let executor = parent(&first[3]);
            let supervisor = Pid::from_raw(parent(&executor).parse().unwrap()).unwrap();
            pidfd_send_signal(
                pidfd_open(supervisor, PidfdFlags::empty()).unwrap(),
                Signal::KILL,
            )
            .unwrap();
            wait_until_named("lost supervisor's adopted tree is reaped", || {
                [&first[3], &executor]
                    .into_iter()
                    .all(|pid| !PathBuf::from(format!("/proc/{pid}")).exists())
            });
            assert_eq!(instance.history(&first[0])["stop_pending"], true);
            assert_eq!(instance.history(&second[0])["stop_pending"], true);
            assert!(PathBuf::from(format!("/proc/{}", second[3])).exists());
            fs::write(root.join("release-fixture-b"), "").unwrap();
            wait_until_named("unaffected sibling finished", || {
                settled(&instance, &second[0])
            });
            assert_eq!(
                instance.history(&second[0])["claims"][0]["outcome"],
                "transitioned"
            );
            assert_eq!(holds(&instance.origin), json!([first[0]]));
            assert!(instance.issue(&["show", waiting])["claim"].is_null());
            return;
        }
        Failure::Parent => {
            let daemon = pidfd_open(Pid::from_child(&runner.0.0), PidfdFlags::empty()).unwrap();
            pidfd_send_signal(daemon, Signal::KILL).unwrap();
            wait_until_named("each surviving supervisor verified its own stop", || {
                holds(&instance.origin) == json!([])
            });
            assert!(
                [&first[3], &second[3]]
                    .into_iter()
                    .all(|pid| !PathBuf::from(format!("/proc/{pid}")).exists())
            );
            assert_eq!(instance.history(&first[0])["recovery"], "interrupted");
            assert_eq!(instance.history(&second[0])["recovery"], "interrupted");
            return;
        }
        Failure::None => (),
    }

    let wrong_stop = http()
        .post(format!(
            "{}/v1/runs/{}/ownership",
            instance.origin, second[0]
        ))
        .bearer_auth(RUNNER)
        .json(&json!({"execution_id":first[1],"observation":"stopped"}))
        .send()
        .unwrap();
    wrong_stop.error_for_status().unwrap();
    assert_eq!(instance.history(&second[0])["stop_pending"], true);

    // The policy withdrawal fences new claims without cancelling the live one.
    instance.set_policy(
        3,
        r#"package shunt.routing
destination := {"kind":"any_user"} if input.issue.task == "parallel issue 1"
destination := {"kind":"agent","pairs":[{"model":"fixture-b","effort":"low"}]} if input.issue.task != "parallel issue 1"
"#,
    );
    fs::write(root.join("release-fixture-a"), "").unwrap();
    wait_until_named("withdrawn profile finished its old claim", || {
        settled(&instance, &first[0])
    });
    let finished = instance.history(&first[0]);
    assert_eq!(finished["claims"][0]["outcome"], "transitioned");
    assert_eq!(instance.history(&second[0])["stop_pending"], true);
    assert!(PathBuf::from(format!("/proc/{}", second[3])).exists());
    assert!(instance.issue(&["show", waiting])["claim"].is_null());
    assert_eq!(marks("fixture-a-").len(), 1);

    fs::write(root.join("release-fixture-b"), "").unwrap();
    wait_until_named("remaining profile reused its verified slot", || {
        marks("fixture-b-").len() == 2
    });
    let next = marks("fixture-b-")
        .into_iter()
        .find(|run| run[0] != second[0])
        .unwrap();
    assert_eq!(&next[2], waiting);
    wait_until_named("all three launches settled and stopped", || {
        settled(&instance, &next[0]) && settled(&instance, &second[0])
    });
    assert_eq!(holds(&instance.origin), json!([]));
}
