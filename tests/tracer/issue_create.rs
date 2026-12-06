use std::io::{Seek as _, Write as _};

use super::quarantine::post;
use super::*;
use shunt::protocol::ISSUE_DESCRIPTION_LIMIT;

fn with_description_input(url: &str, bytes: &[u8], args: &[&str]) -> std::process::Output {
    let mut input = tempfile::tempfile().unwrap();
    input.write_all(bytes).unwrap();
    input.rewind().unwrap();
    command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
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
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let request = Uuid::new_v4().to_string();
    let markdown = "  # Review 📝\r\n\r\n- `receipt-witness`\n\n";
    let create = || {
        let output = with_description_input(&url, markdown.as_bytes(), &["--request-id", &request]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let created = create();
    let id = created["issue_id"].as_str().unwrap();
    let view = cli(&url, &["show", id]);
    assert_eq!(view["title"], "Checklist");
    assert_eq!(view["description"], markdown);
    assert!(view.get("task").is_none());
    let page = cli(&url, &["list", "--json", "--search", "checklist"]);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["title"], "Checklist");
    assert!(page["items"][0].get("description").is_none());
    let page = cli(&url, &["list", "--json", "--search", "receipt-witness"]);
    assert_eq!(page["items"], json!([]));

    let response = http()
        .patch(format!("{url}/v1/issues/{id}"))
        .bearer_auth(USER)
        .json(&json!({"task": "Updated title", "base_version": view["version"]}))
        .send()
        .unwrap();
    assert_eq!(response.status(), 204);
    let edit = cli(&url, &["show", id]);
    assert_eq!(edit["title"], "Updated title");
    assert_eq!(edit["description"], markdown);
    let events = super::blockers::issue_activity(&url, id, 0);
    assert_eq!(create()["issue_id"], id);
    for (title, description) in [("Checklist", "changed"), ("Updated title", markdown)] {
        let response = post(
            &format!("{url}/v1/issues"),
            USER,
            json!({"request_id":request, "title":title, "description":description}),
        );
        assert_eq!(response.status(), 409);
    }
    assert_eq!(cli(&url, &["show", id]), edit);
    assert_eq!(super::blockers::issue_activity(&url, id, 0), events);

    let literal = cli(
        &url,
        &[
            "create",
            "--title",
            "Another issue",
            "--description",
            "@notes.md",
        ],
    );
    let view = cli(&url, &["show", literal["issue_id"].as_str().unwrap()]);
    assert_eq!(view["description"], "@notes.md");
}

#[test]
fn issue_create_rejects_invalid_or_oversized_description_and_requires_title() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let bounded = "é".repeat(ISSUE_DESCRIPTION_LIMIT / 2);
    let output = with_description_input(&url, bounded.as_bytes(), &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let created: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        cli(&url, &["show", created["issue_id"].as_str().unwrap()])["description"],
        bounded
    );

    let oversized = format!("{bounded}x");
    for (bytes, reason) in [
        (oversized.as_bytes(), "exceeds"),
        (b"# bad \xff".as_slice(), "must be UTF-8"),
    ] {
        let output = with_description_input(&url, bytes, &[]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason));
    }
    let output = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", &url)
        .args(["issue", "create", "--description", "requires title"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--title"));

    let route = &format!("{url}/v1/issues");
    assert_eq!(
        post(
            route,
            USER,
            json!({"request_id":Uuid::new_v4(),"title":"API title","description":oversized})
        )
        .status(),
        422
    );
    assert_eq!(
        post(
            route,
            USER,
            json!({"request_id":Uuid::new_v4(),"task":"Legacy input"})
        )
        .status(),
        422
    );
    assert_eq!(
        cli(&url, &["list", "--json"])["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
