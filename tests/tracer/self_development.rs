use super::blockers::{issue_activity, new_issue};
use super::installed_acceptance::{ACCEPTED, check_workflow};
use super::transitions::{actor_write, observed};
use super::*;

const DOC: &str = "docs/local-tracer.md";
const INSTRUCTION: &str = "Use a disposable database and repository for each acceptance rehearsal.";
const PROOF: &str = "verification";

fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn artifact(url: &str, args: &[&str]) -> Value {
    let result = command()
        .env("SHUNT_SERVER", url)
        .env("SHUNT_API_KEY", USER)
        .arg("artifact")
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    if result.stdout.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&result.stdout).unwrap()
    }
}

#[test]
#[ignore = "operator rehearsal requires a local Shunt Git checkout"]
fn accepts_a_checked_shunt_documentation_commit() {
    let fixture = Fixture::new();
    let source = fixture.root.path().join("source");
    let verifier = fixture.root.path().join("verifier");
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"));
    let clone = |from: &Path, to: &Path| {
        git(
            fixture.root.path(),
            &[
                "clone",
                "--quiet",
                "--depth=1",
                &format!("file://{}", from.display()),
                to.to_str().unwrap(),
            ],
        );
    };
    clone(checkout, &source);
    clone(&source, &verifier);
    let revision = String::from_utf8(git(&source, &["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    let original = fs::read(source.join(DOC)).unwrap();

    let (_server, url) = check_workflow(&fixture);
    declare_fixture_repository(&url, &source, &revision, "work");
    let prompt = Uuid::new_v4();
    let prompt_path = format!("{url}/v1/projects/default/context/items/{prompt}");
    let set_prompt = |base, body: &str| {
        http()
            .put(&prompt_path)
            .bearer_auth(USER)
            .json(&json!({"base_revision":base,
                "item":{"scope":{"scope":"project","project_id":"default"},"position":0,
                "name":"rehearsal instruction","payload":{"kind":"prompt","body":body}}
            }))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
    };
    set_prompt(0, INSTRUCTION);
    let issue = new_issue(&url, "Document disposable acceptance rehearsals");
    let started = fixture.root.path().join("claimed-run");
    let mut runner = run_runner(
        &url,
        r#"
        set -eu
        export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
        input=$(cat)
        printf '%s' "$input" | grep -Fq -- "$1"
        test "$(git -C work rev-parse HEAD)" = "$2"
        candidate=$("$SHUNT_AGENT_CLI" issue queue | jq -ce --arg id "$3" '.[] | select(.issue == $id)')
        "$SHUNT_AGENT_CLI" issue claim --candidate "$candidate" >/dev/null
        before=$("$SHUNT_AGENT_CLI" issue actions "$3")
        base=$(printf '%s' "$before" | jq -er '.version')
        workflow=$(printf '%s' "$before" | jq -er '.workflow_revision')
        printf '\n%s\n' "$1" >> work/docs/local-tracer.md
        git -C work add -- docs/local-tracer.md
        git -C work -c user.name=Shunt -c user.email=shunt@example.invalid commit --quiet             -m 'docs: use disposable acceptance fixtures'
        git -C work format-patch -1 --stdout HEAD > change.patch
        receipt=$("$SHUNT_AGENT_CLI" artifact attach "$3" verification --file change.patch --base-version "$base")
        if "$SHUNT_AGENT_CLI" issue comment "$3" --base-version "$base" --body 'This stale write must not stick' 2>stale; then
            exit 9
        fi
        grep -Fq 'HTTP 409' stale
        next=$(printf '%s' "$receipt" | jq -er '.issue_version')
        "$SHUNT_AGENT_CLI" issue transition "$3" submit --base-version "$next" --workflow-revision "$workflow" >/dev/null
        printf '%s\n' "$SHUNT_AGENT_RUN" > "$4.tmp"
        mv "$4.tmp" "$4"
        printf '{"input_tokens":11,"output_tokens":2,"scope":"synthetic_local_fixture"}\n' > "$SHUNT_USAGE_FILE"
        printf 'documentation commit %s\n' "$(git -C work rev-parse HEAD)"
        "#,
        &[
            Path::new(INSTRUCTION),
            Path::new(&revision),
            Path::new(&issue),
            &started,
        ],
    );
    wait_until_named("repository change submitted by the local runner", || {
        started.exists()
    });
    let review = observed(&url, &issue);
    assert_eq!(cli(&url, &["comments", &issue])["items"], json!([]));
    assert_eq!(review["artifact_gates"]["accept"][0]["status"], "stale");
    let original_proof = artifact(&url, &["current", &issue, PROOF]);
    assert_eq!(original_proof["version"], 1);
    let old = original_proof["version_id"].as_str().unwrap();
    let patch_file = fixture.root.path().join("accepted.patch");
    let patch_path = patch_file.to_str().unwrap();
    artifact(
        &url,
        &["get", &issue, PROOF, "--version", "1", "--out", patch_path],
    );
    let patch = fs::read(&patch_file).unwrap();
    let commit = String::from_utf8_lossy(&patch)
        .split_whitespace()
        .nth(1)
        .expect("commit identity in git format-patch")
        .to_owned();
    assert_ne!(commit, revision);
    assert_eq!(commit.len(), revision.len());
    assert_eq!(
        git(&verifier, &["rev-parse", "HEAD"]),
        format!("{revision}\n").as_bytes()
    );
    git(&verifier, &["apply", "--index", "--check", patch_path]);
    git(&verifier, &["apply", "--index", patch_path]);
    git(&verifier, &["diff", "--cached", "--check"]);
    assert!(git(&verifier, &["diff", "--cached", "--summary"]).is_empty());
    assert_eq!(
        git(&verifier, &["diff", "--cached", "--name-only"]),
        format!("{DOC}\n").as_bytes()
    );
    assert_eq!(
        fs::read(verifier.join(DOC)).unwrap(),
        [original.as_slice(), format!("\n{INSTRUCTION}\n").as_bytes()].concat()
    );
    assert_eq!(fs::read(source.join(DOC)).unwrap(), original);
    assert!(git(&source, &["status", "--porcelain"]).is_empty());

    // The owner makes the checked bytes current for the Check state. The
    // external actor, not the owner or harness, takes the configured action.
    let proof = artifact(
        &url,
        &[
            "reaffirm",
            &issue,
            PROOF,
            old,
            "--base-version",
            &review["version"].to_string(),
            "--request-id",
            &Uuid::new_v4().to_string(),
        ],
    );
    let view = observed(&url, &issue);
    assert_eq!(view["version"], proof["issue_version"]);
    assert_eq!(view["artifact_gates"]["accept"][0]["status"], "satisfied");
    let response: Value = actor_write(
        &url,
        &issue,
        "accept",
        EXTERNAL,
        &view,
        json!({"base_version":view["version"],"evidence_versions":[proof["version_id"]]}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(response["workflow_state"], ACCEPTED);
    let pin = cli(&url, &["show", &issue])["transition_evidence"].clone();
    assert_eq!(pin["actor"], "external:tracer");
    assert_eq!(pin["action"], "accept");
    assert_eq!(pin["artifacts"][0]["version_id"], proof["version_id"]);

    let replacement = fixture.root.path().join("replacement");
    fs::write(&replacement, b"later replacement\n").unwrap();
    let replaced = artifact(
        &url,
        &[
            "attach",
            &issue,
            PROOF,
            "--file",
            replacement.to_str().unwrap(),
            "--base-version",
            &response["version"].to_string(),
        ],
    );
    assert_ne!(replaced["version_id"], proof["version_id"]);
    assert_eq!(cli(&url, &["show", &issue])["transition_evidence"], pin);
    fs::remove_file(&patch_file).unwrap();
    artifact(
        &url,
        &[
            "get",
            &issue,
            PROOF,
            "--version",
            &proof["version"].to_string(),
            "--out",
            patch_path,
        ],
    );
    assert_eq!(fs::read(&patch_file).unwrap(), patch);

    let run = fs::read_to_string(&started).unwrap();
    let run = run.trim();
    Uuid::parse_str(run).unwrap();
    let mut history = Value::Null;
    wait_until_named("repository change settled and stop verified", || {
        history = cli(&url, &["show", &issue, "--run", run])["run"].clone();
        !history["settlement"].is_null() && history["stop_pending"] == false
    });
    assert_eq!(history["claims"][0]["outcome"], "transitioned");
    assert_eq!(history["claims"][0]["issue_id"], issue);
    assert_eq!(history["repositories"][0]["repository"]["commit"], revision);
    assert_eq!(history["launch_context"]["instructions"], INSTRUCTION);
    assert_eq!(
        history["launch_context"]["prompts"][0]["source"]["item_id"],
        prompt.to_string()
    );
    assert_eq!(history["settlement"]["outcome"], "progress");
    assert_eq!(
        history["settlement"]["process"],
        json!({"status":"exited","code":0,"checkouts":[{"checkout_dir":"work","commit":revision}]})
    );
    assert_eq!(history["settlement"]["usage"]["raw"]["input_tokens"], 11);
    let log = format!("documentation commit {commit}\n");
    assert!(
        history["logs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|chunk| chunk["text"] == log)
    );
    let events = issue_activity(&url, &issue, 0);
    assert!(
        events
            .iter()
            .any(|event| event["kind"] == "issue_transitioned"
                && event["action"] == "accept"
                && event["issue_version"] == pin["issue_version"])
    );

    rustix::process::kill_process(
        rustix::process::Pid::from_child(&runner.0),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    // The harness has settled and its exact stop is already verified. The
    // watcher itself may exit via SIGTERM rather than a graceful exit status.
    use std::os::unix::process::ExitStatusExt as _;
    let exit = runner.wait_for_exit();
    assert!(
        exit.success() || exit.signal() == Some(rustix::process::Signal::TERM.as_raw()),
        "{exit}"
    );
}
