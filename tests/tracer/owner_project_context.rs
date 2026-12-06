use super::restore::restore_copy;
use super::*;
use reqwest::blocking::Response;

const UNQUALIFIED: &str = "/v1/context/items";
const CONFIGURED: &str = "/v1/projects/default/context/items";
const SIBLING: &str = "/v1/projects/ops/context/items";
const SELECTOR: &str = "Ops / West";

fn item(scope: Value, name: &str, payload: Value) -> Value {
    json!({"scope":scope,"position":0,"name":name,"payload":payload})
}

fn put(url: &str, collection: &str, id: Uuid, key: &str, base: i64, item: &Value) -> Response {
    http()
        .put(format!("{url}{collection}/{id}"))
        .bearer_auth(key)
        .json(&json!({"base_revision":base,"item":item}))
        .send()
        .unwrap()
}

fn remove(url: &str, collection: &str, id: Uuid, key: &str, base: i64) -> Response {
    http()
        .delete(format!("{url}{collection}/{id}"))
        .bearer_auth(key)
        .query(&[("base_revision", base)])
        .send()
        .unwrap()
}

fn record(response: Response) -> Value {
    response.error_for_status().unwrap().json().unwrap()
}

fn context_command(url: &str, selector: &str, args: &[&str]) -> Value {
    let output = command()
        .env("SHUNT_API_KEY", USER)
        .env("SHUNT_SERVER", url)
        .args(["--project", selector, "context"])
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
fn unqualified_context_items_are_read_only() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let id = Uuid::from_u128(1);
    let local = |body: &str| {
        item(
            json!({"scope":"project","project_id":"default"}),
            "configured",
            json!({"kind":"prompt","body":body}),
        )
    };
    let read = |collection: &str, query: &[(&str, i64)]| {
        record(
            http()
                .get(format!("{url}{collection}/{id}"))
                .bearer_auth(USER)
                .query(query)
                .send()
                .unwrap(),
        )
    };
    let list = |collection: &str| {
        record(
            http()
                .get(format!("{url}{collection}"))
                .bearer_auth(USER)
                .send()
                .unwrap(),
        )
    };

    assert_eq!(
        put(&url, UNQUALIFIED, id, USER, 0, &local("initial")).status(),
        405
    );
    assert_eq!(list(UNQUALIFIED)["items"], json!([]));
    record(put(&url, CONFIGURED, id, USER, 0, &local("initial")));

    let original = read(CONFIGURED, &[]);
    assert_eq!(original["revision"], 1);
    assert_eq!(original["payload"]["body"], "initial");
    assert_eq!(read(UNQUALIFIED, &[]), original);
    assert_eq!(list(UNQUALIFIED), list(CONFIGURED));
    assert_eq!(
        put(&url, UNQUALIFIED, id, USER, 1, &local("replacement")).status(),
        405
    );
    assert_eq!(remove(&url, UNQUALIFIED, id, USER, 1).status(), 405);
    assert_eq!(read(UNQUALIFIED, &[]), original);

    let deleted = record(remove(&url, CONFIGURED, id, USER, 1));
    assert_eq!(deleted["revision"], 2);
    assert_eq!(deleted["deleted"], true);
    assert_eq!(read(UNQUALIFIED, &[]), read(CONFIGURED, &[]));
    assert_eq!(read(UNQUALIFIED, &[("revision", 1)]), original);
}

#[test]
fn owner_selects_project_context_without_crossing_revision_or_write_scope() {
    let mut fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let configured = record(
        http()
            .get(format!("{url}/v1/projects/default/pickup"))
            .bearer_auth(USER)
            .send()
            .unwrap(),
    );
    record(
        http()
            .post(format!("{url}/v1/projects"))
            .bearer_auth(USER)
            .json(&json!({"id":"ops","name":SELECTOR,
            "workflow_id":configured["default_workflow_id"],
            "workflow_revision":shunt::workflow::WORKFLOW_REVISION}))
            .send()
            .unwrap(),
    );

    let shared = Uuid::from_u128(1);
    let local = Uuid::from_u128(2);
    let repo = Uuid::from_u128(3);
    let scoped = json!({"scope":"project","project_id":"ops"});
    let state_scope = json!({"scope":"project_state","project_id":"ops",
        "state_id":shunt::workflow::WorkflowStateId::IMPLEMENT});
    let prompt = |scope, name: &str| item(scope, name, json!({"kind":"prompt","body":"fixture"}));
    let global = prompt(json!({"scope":"global"}), "shared");
    let default = prompt(
        json!({"scope":"project","project_id":"default"}),
        "configured",
    );
    let sibling = prompt(scoped.clone(), "sibling");
    let repository = |scope| {
        item(
            scope,
            "work",
            json!({
                "kind":"repository","source":fixture.repo.to_str().unwrap(),"reference":"main","checkout_dir":"work/repo"
            }),
        )
    };

    record(put(&url, CONFIGURED, shared, USER, 0, &global));
    record(put(&url, CONFIGURED, local, USER, 0, &default));
    let file = fixture.root.path().join("context-item.json");
    fs::write(&file, repository(scoped.clone()).to_string()).unwrap();
    let first = context_command(
        &url,
        SELECTOR,
        &[
            "put",
            &repo.to_string(),
            "--base-revision",
            "0",
            "--file",
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(first["scope"], scoped);
    let second = record(put(
        &url,
        SIBLING,
        repo,
        USER,
        1,
        &repository(state_scope.clone()),
    ));
    assert_eq!(second["scope"], state_scope);
    let historical = context_command(&url, "ops", &["show", &repo.to_string(), "--revision", "1"]);
    assert_eq!(historical["scope"], scoped);
    assert_eq!(historical["payload"]["kind"], "repository");
    assert_eq!(
        context_command(&url, SELECTOR, &["show", &repo.to_string()])["revision"],
        2
    );

    let get =
        |path: &str, id: Uuid, key: &str| http().get(format!("{url}{path}/{id}")).bearer_auth(key);
    assert_eq!(
        get(UNQUALIFIED, repo, USER)
            .query(&[("revision", 1)])
            .send()
            .unwrap()
            .status(),
        404
    );
    assert_eq!(get(SIBLING, local, USER).send().unwrap().status(), 404);
    assert_eq!(get(SIBLING, shared, USER).send().unwrap().status(), 200);
    for key in [RUNNER, EXTERNAL] {
        assert_eq!(get(SIBLING, repo, key).send().unwrap().status(), 403);
        assert_eq!(
            put(
                &url,
                SIBLING,
                repo,
                key,
                2,
                &repository(state_scope.clone())
            )
            .status(),
            403
        );
        assert_eq!(remove(&url, SIBLING, repo, key, 2).status(), 403);
    }
    let missing = Uuid::from_u128(6);
    assert_eq!(put(&url, SIBLING, missing, USER, 0, &default).status(), 422);
    assert_eq!(put(&url, SIBLING, missing, USER, 0, &global).status(), 422);
    assert_eq!(put(&url, SIBLING, shared, USER, 1, &sibling).status(), 404);
    assert_eq!(put(&url, SIBLING, local, USER, 0, &sibling).status(), 404);
    assert_eq!(
        put(
            &url,
            CONFIGURED,
            repo,
            USER,
            2,
            &repository(state_scope.clone())
        )
        .status(),
        404
    );
    assert_eq!(
        put(
            &url,
            SIBLING,
            repo,
            USER,
            2,
            &repository(json!({"scope":"global"}))
        )
        .status(),
        422
    );
    assert_eq!(remove(&url, CONFIGURED, repo, USER, 2).status(), 404);
    assert_eq!(remove(&url, SIBLING, shared, USER, 1).status(), 404);
    assert_eq!(
        get(UNQUALIFIED, shared, USER)
            .send()
            .unwrap()
            .json::<Value>()
            .unwrap()["revision"],
        1
    );

    for id in 10..=40 {
        record(put(&url, SIBLING, Uuid::from_u128(id), USER, 0, &sibling));
    }
    let page = context_command(&url, SELECTOR, &["list"]);
    let ids = |page: &Value| {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["item_id"].as_str().unwrap().parse::<Uuid>().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(&page),
        [shared, repo]
            .into_iter()
            .chain((10..=39).map(Uuid::from_u128))
            .collect::<Vec<_>>()
    );
    let cursor = page["next_cursor"].as_str().unwrap();
    let forged = cursor.replacen("ops:", "default:", 1);
    for cursor in [cursor, &forged] {
        assert_eq!(
            http()
                .get(format!("{url}{UNQUALIFIED}"))
                .bearer_auth(USER)
                .query(&[("cursor", cursor)])
                .send()
                .unwrap()
                .status(),
            422
        );
    }
    let deleted = context_command(
        &url,
        SELECTOR,
        &[
            "delete",
            &Uuid::from_u128(40).to_string(),
            "--base-revision",
            "1",
        ],
    );
    assert_eq!(deleted["deleted"], true);
    let continued = context_command(&url, "ops", &["list", "--cursor", cursor]);
    assert_eq!(ids(&continued), [Uuid::from_u128(40)]);
    assert_eq!(continued["items"][0]["revision"], 1);
    assert_eq!(continued["items"][0]["deleted"], false);
    let default_page = record(
        http()
            .get(format!("{url}{UNQUALIFIED}"))
            .bearer_auth(USER)
            .send()
            .unwrap(),
    );
    assert_eq!(ids(&default_page), [shared, local]);

    fixture.db = restore_copy(&fixture, server).join("shunt.sqlite");
    let (_server, restored) = fixture.server("");
    assert_eq!(
        context_command(
            &restored,
            SELECTOR,
            &["show", &repo.to_string(), "--revision", "1"]
        ),
        historical
    );
    assert_eq!(
        context_command(&restored, SELECTOR, &["list", "--cursor", cursor]),
        continued
    );
    assert_eq!(
        put(&restored, SIBLING, repo, USER, 2, &repository(state_scope)).status(),
        409
    );
    assert_eq!(remove(&restored, SIBLING, repo, USER, 2).status(), 409);
}
