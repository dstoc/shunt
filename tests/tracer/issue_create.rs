use std::io::{Seek as _, Write as _};

use super::blockers::issue_activity_as;
use super::deployment::NamedInstance;
use super::quarantine::post;
use super::*;
use shunt::protocol::ISSUE_DESCRIPTION_LIMIT;

fn with_description_input(
    instance: &NamedInstance,
    bytes: &[u8],
    args: &[&str],
) -> std::process::Output {
    let mut input = tempfile::tempfile().unwrap();
    input.write_all(bytes).unwrap();
    input.rewind().unwrap();
    instance
        .cli()
        .env("SHUNT_PROJECT", "work/default")
        .args([
            "issue",
            "create",
            "--title",
            "Checklist",
            "--description",
            "-",
        ])
        .args(args)
        .stdin(input)
        .output()
        .unwrap()
}

#[test]
fn issue_create_keeps_description_bytes_and_exact_receipt_after_title_edit() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let request = Uuid::new_v4().to_string();
    let markdown = "  # Review 📝\r\n\r\n- `receipt-witness`\n\n";
    let create = || {
        let output =
            with_description_input(&instance, markdown.as_bytes(), &["--request-id", &request]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let created = create();
    let id = created["issue_id"].as_str().unwrap();
    let view = instance.issue(&["show", id]);
    assert_eq!(view["title"], "Checklist");
    assert_eq!(view["description"], markdown);
    assert!(view.get("task").is_none());
    let page = instance.issue(&["list", "--json", "--search", "checklist"]);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["title"], "Checklist");
    assert!(page["items"][0].get("description").is_none());
    let page = instance.issue(&["list", "--json", "--search", "receipt-witness"]);
    assert_eq!(page["items"], json!([]));

    let response = http()
        .patch(format!("{url}/v1/projects/default/issues/{id}"))
        .bearer_auth(owner)
        .json(&json!({"task": "Updated title", "base_version": view["version"]}))
        .send()
        .unwrap();
    assert_eq!(response.status(), 204);
    let edit = instance.issue(&["show", id]);
    assert_eq!(edit["title"], "Updated title");
    assert_eq!(edit["description"], markdown);
    let events = issue_activity_as(url, id, 0, owner);
    assert_eq!(create(), created);
    for (title, description) in [("Checklist", "changed"), ("Updated title", markdown)] {
        let response = post(
            &format!("{url}/v1/projects/default/issues"),
            owner,
            json!({"request_id":request, "title":title, "description":description}),
        );
        assert_eq!(response.status(), 409);
    }
    assert_eq!(instance.issue(&["show", id]), edit);
    assert_eq!(issue_activity_as(url, id, 0, owner), events);

    let literal = instance.issue(&[
        "create",
        "--title",
        "Another issue",
        "--description",
        "@notes.md",
    ]);
    let view = instance.issue(&["show", literal["issue_id"].as_str().unwrap()]);
    assert_eq!(view["description"], "@notes.md");
}

#[test]
fn issue_create_rejects_invalid_or_oversized_description_and_requires_title() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let bounded = "é".repeat(ISSUE_DESCRIPTION_LIMIT / 2);
    let output = with_description_input(&instance, bounded.as_bytes(), &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let created: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        instance.issue(&["show", created["issue_id"].as_str().unwrap()])["description"],
        bounded
    );

    let oversized = format!("{bounded}x");
    for (bytes, reason) in [
        (oversized.as_bytes(), "exceeds"),
        (b"# bad \xff".as_slice(), "must be UTF-8"),
    ] {
        let output = with_description_input(&instance, bytes, &[]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason));
    }
    let output = instance
        .cli()
        .env("SHUNT_PROJECT", "work/default")
        .args(["issue", "create", "--description", "requires title"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--title"));

    let route = &format!("{url}/v1/projects/default/issues");
    assert_eq!(
        post(
            route,
            owner,
            json!({"request_id":Uuid::new_v4(),"title":"API title","description":oversized})
        )
        .status(),
        422
    );
    assert_eq!(
        post(
            route,
            owner,
            json!({"request_id":Uuid::new_v4(),"task":"Legacy input"})
        )
        .status(),
        422
    );
    assert_eq!(
        instance.issue(&["list", "--json"])["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn member_selects_live_workflow_once_and_retries_original_intent() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let ok = |response: reqwest::blocking::Response| {
        response
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let register = |name| {
        let id = Uuid::new_v4();
        let initial = Uuid::new_v4();
        ok(post(
            &format!("{url}/v1/workflows"),
            owner,
            json!({
                "id":id,"name":name,"initial_state_id":initial,
                "states":[{"id":initial,"name":"Intake","category":"active","position":0}],
                "transitions":[]
            }),
        ))
    };
    let mut live = register("Alternate workflow");
    let retired = register("Retired workflow");
    let selected = live["id"].as_str().unwrap().to_owned();
    let retired_id = retired["id"].as_str().unwrap();
    let starter = ok(http()
        .get(format!("{url}/v1/projects/default/pickup"))
        .bearer_auth(owner)
        .send()
        .unwrap())["default_workflow_id"]
        .clone();
    http()
        .delete(format!("{url}/v1/workflows/{retired_id}"))
        .bearer_auth(owner)
        .query(&[("base_revision", retired["revision"].as_u64().unwrap())])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();

    let key_file = root.path().join("workflow-member.key");
    let key = command()
        .args(["member", "key", "--key-file"])
        .arg(&key_file)
        .output()
        .unwrap();
    assert!(key.status.success(), "{key:?}");
    let key: Value = serde_json::from_slice(&key.stdout).unwrap();
    ok(post(
        &format!("{url}/v1/members"),
        owner,
        json!({"id":"workflow-editor","fingerprint":key["fingerprint"]}),
    ));
    let member = fs::read_to_string(key_file).unwrap();
    let member = member.trim();

    let collection = format!("{url}/v1/projects/default/issues");
    let create = |request| post(&collection, member, request);
    let body = |title: &str| json!({"title":title,"request_id":Uuid::new_v4()});
    for (selector, status) in [
        (json!("not-a-uuid"), 422),
        (json!(Uuid::new_v4()), 404),
        (json!(retired_id), 404),
    ] {
        let mut bad = body("Should not be numbered");
        bad["workflow_id"] = selector;
        assert_eq!(create(bad).status(), status);
    }
    let mut explicit = body("Explicit workflow");
    explicit["workflow_id"] = json!(selected);
    let result = instance
        .cli()
        .env("SHUNT_API_KEY", member)
        .env("SHUNT_PROJECT", "work/default")
        .args([
            "issue",
            "create",
            "--workflow-id",
            &selected,
            "--title",
            explicit["title"].as_str().unwrap(),
            "--request-id",
            explicit["request_id"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let one: Value = serde_json::from_slice(&result.stdout).unwrap();
    let show = |number: &str| instance.issue(&["show", number]);
    assert_eq!(show("1")["issue_id"], one["issue_id"]);
    assert_eq!(show("1")["workflow_state"], live["initial_state_id"]);
    assert_eq!(show("1")["workflow_revision"], live["revision"]);

    let implicit = body("Default workflow");
    let two = ok(create(implicit.clone()));
    assert_eq!(show("2")["issue_id"], two["issue_id"]);
    assert_eq!(
        show("2")["workflow_revision"],
        shunt::workflow::WORKFLOW_REVISION
    );

    live["description"] = json!("Published after the first issue");
    let newer = ok(http()
        .put(format!("{url}/v1/workflows/{selected}"))
        .bearer_auth(owner)
        .json(&live)
        .send()
        .unwrap());
    assert_ne!(newer["revision"], live["revision"]);
    http()
        .put(format!("{url}/v1/projects/default/default-workflow"))
        .bearer_auth(owner)
        .json(&json!({"workflow_id":selected,"base_revision":1}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(ok(create(explicit.clone())), one);
    assert_eq!(ok(create(implicit.clone())), two);
    for change in [json!(null), starter] {
        let mut bad = explicit.clone();
        bad["workflow_id"] = change;
        assert_eq!(create(bad).status(), 409);
    }
    let mut was_default = implicit;
    was_default["workflow_id"] = json!(selected);
    assert_eq!(create(was_default).status(), 409);
    assert_eq!(
        show("2")["workflow_revision"],
        shunt::workflow::WORKFLOW_REVISION
    );
    let three = ok(create(body("New default workflow")));
    assert_eq!(show("3")["issue_id"], three["issue_id"]);
    assert_eq!(show("3")["workflow_state"], newer["initial_state_id"]);
    assert_eq!(show("3")["workflow_revision"], newer["revision"]);
    assert_eq!(
        instance.issue(&["list", "--json"])["items"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}
