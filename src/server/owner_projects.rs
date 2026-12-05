//! Owner project routes. Only the private fixture can mount registry writes.
use super::*;
use crate::issue_edit::EditIssue;
use crate::project_pause::{PROJECT_BODY_LIMIT, PROJECTS, ProjectPage};
use axum::extract::rejection::JsonRejection;

#[derive(Clone, Copy)]
pub(super) enum Scope {
    Configured,
    #[cfg(test)]
    Registry,
}

impl Scope {
    pub(super) fn select<'a>(self, db: &Store, key: &str, id: &'a str) -> Result<&'a str, Error> {
        match self {
            Self::Configured => db.owner_issue_project(key, Some(id)),
            #[cfg(test)]
            Self::Registry => db.owner_registry_project(key, id),
        }
    }
}

pub(super) fn routes(scope: Scope) -> Router<App> {
    let collection = get(list);
    #[cfg(test)]
    let collection = if matches!(scope, Scope::Registry) {
        collection.post(create_project)
    } else {
        collection
    };
    Router::new()
        .route(
            PROJECTS,
            collection.layer(DefaultBodyLimit::max(PROJECT_BODY_LIMIT)),
        )
        .route(
            "/v1/projects/{project}/issues",
            get(issues::list).post(create),
        )
        .route(
            "/v1/projects/{project}/issues/{id}",
            get(detail).patch(edit),
        )
        .layer(Extension(scope))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectQuery {
    selector: Option<String>,
    after: Option<String>,
}

async fn list(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<ProjectPage>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| {
            db.owner_projects(
                &key,
                matches!(scope, Scope::Configured),
                query.selector.as_deref(),
                query.after.as_deref(),
            )
        })
        .await?,
    ))
}

#[cfg(test)]
async fn create_project(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<crate::project_pause::CreateProject>,
) -> Result<Json<crate::project_pause::ProjectRecord>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.change(move |db| db.owner_create_project(&key, body))
            .await?,
    ))
}

async fn detail(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path((project, id)): Path<(String, Uuid)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let key = bearer(&headers)?;
    Ok(Json(
        app.db(move |db| {
            let project = scope.select(db, &key, &project)?;
            db.show_in_project(project, id)
        })
        .await?,
    ))
}

async fn edit(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    Path((project, id)): Path<(String, Uuid)>,
    headers: HeaderMap,
    body: Result<Json<EditIssue>, JsonRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    issues::edit_with_scope(app, key, id, Some((scope, project)), body).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{self, Api};
    use crate::issue_reference::{ConfiguredProject, IssueReference};
    use reqwest::Method;

    const OWNER: &str = "fixture-owner";
    const RUNNER: &str = "fixture-runner";
    const EXTERNAL: &str = "ext_fixture";
    const NAME: &str = "Ops / Night Shift";

    #[tokio::test]
    async fn private_owner_routes_scope_registry_issues_and_versioned_edits() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let store = Store::open(
            &directory.path().join("private.sqlite"),
            Keys::new(&"ab".repeat(32), OWNER, RUNNER, Some(EXTERNAL))?,
            Err("disposable fixture has no repository".into()),
            String::new(),
            None,
        )?;
        let (_shutdown, stopped) = watch::channel(());
        let app = App {
            store: Arc::new(Mutex::new(store)),
            stopped: Stopped(stopped),
            wake: watch::channel(()).0,
            delivery: watch::channel(Delivery::Ready).0,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(
            axum::serve(listener, routes(Scope::Registry).with_state(app)).into_future(),
        );
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let api = Api::new(&origin)?;
            let send = |method, path: &str, key, body: &Value| {
                api.request(method, path, key)
                    .timeout(std::time::Duration::from_secs(5))
                    .json(body)
                    .send()
                    .unwrap()
            };
            let read = |path: &str, key| {
                api.get(path, key)
                    .timeout(std::time::Duration::from_secs(5))
                    .send()
                    .unwrap()
            };
            let json = |response: reqwest::blocking::Response| -> Value {
                response.error_for_status().unwrap().json().unwrap()
            };
            let initial = json(read(PROJECTS, OWNER));
            let workflow_id = initial["items"][0]["default_workflow_id"].clone();
            let workflow = json!({
                "id":"ops-7","name":NAME,"workflow_id":workflow_id,
                "workflow_revision":shunt::workflow::WORKFLOW_REVISION
            });
            let local = "/v1/projects/default/issues";
            let sibling = "/v1/projects/ops-7/issues";
            for key in [RUNNER, EXTERNAL] {
                assert_eq!(read(PROJECTS, key).status(), 403);
                assert_eq!(send(Method::POST, PROJECTS, key, &workflow).status(), 403);
            }
            assert_eq!(
                json(send(Method::POST, PROJECTS, OWNER, &workflow))["name"],
                NAME
            );
            assert_eq!(
                json(read(PROJECTS, OWNER))["items"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
            let request_id = Uuid::new_v4();
            let request = |task| json!({"task":task,"request_id":request_id});
            let left = json(send(Method::POST, local, OWNER, &request("local")));
            let right = json(send(Method::POST, sibling, OWNER, &request("sibling")));
            assert_ne!(left, right);
            for (path, record, task) in [(local, &left, "local"), (sibling, &right, "sibling")] {
                assert_eq!(
                    json(send(Method::POST, path, OWNER, &request(task))),
                    *record
                );
            }
            let owner = ConfiguredProject {
                api: &api,
                owner_key: OWNER,
            };
            assert_eq!(owner.owner_collection_path(Some(NAME))?, sibling);
            assert_eq!(owner.owner_collection_path(Some("ops-7"))?, sibling);
            assert!(
                owner
                    .owner_collection_path(Some("ops / Night Shift"))
                    .is_err()
            );
            let left_path =
                owner.owner_issue_path(&"default/1".parse::<IssueReference>().unwrap())?;
            let right_path =
                owner.owner_issue_path(&format!("{NAME}/1").parse::<IssueReference>().unwrap())?;
            assert_eq!(
                left_path,
                format!("{local}/{}", left["issue_id"].as_str().unwrap())
            );
            assert_eq!(
                right_path,
                format!("{sibling}/{}", right["issue_id"].as_str().unwrap())
            );
            assert_eq!(
                json(read(&right_path, OWNER))["hold_reason"],
                "project_pickup_unsupported"
            );
            let edit = json!({"task":"edited sibling","base_version":1});
            let wrong = format!("{local}/{}", right["issue_id"].as_str().unwrap());
            assert_eq!(read(&wrong, OWNER).status(), 404);
            assert_eq!(send(Method::PATCH, &wrong, OWNER, &edit).status(), 404);
            for key in [RUNNER, EXTERNAL] {
                assert_eq!(read(sibling, key).status(), 403);
                assert_eq!(read(&right_path, key).status(), 403);
                assert_eq!(
                    send(Method::POST, sibling, key, &request("sibling")).status(),
                    403
                );
                assert_eq!(send(Method::PATCH, &right_path, key, &edit).status(), 403);
            }
            assert_eq!(send(Method::PATCH, &right_path, OWNER, &edit).status(), 204);
            assert_eq!(send(Method::PATCH, &right_path, OWNER, &edit).status(), 409);
            assert_eq!(json(read(&right_path, OWNER))["task"], "edited sibling");
            assert_eq!(json(read(&left_path, OWNER))["version"], 1);
            for project in [local, sibling] {
                let second = json!({"task":"second","request_id":Uuid::new_v4()});
                json(send(Method::POST, project, OWNER, &second));
            }
            let page = json(read(&format!("{sibling}?limit=1"), OWNER));
            let cursor = page["next_cursor"].as_str().unwrap();
            assert_eq!(
                read(&format!("{local}?cursor={cursor}"), OWNER).status(),
                422
            );
            assert_eq!(
                json(read(&format!("{sibling}?cursor={cursor}"), OWNER))["items"][0]["number"],
                2
            );
            assert_eq!(read("/v1/projects/unknown/issues", OWNER).status(), 404);
            assert!(!client::request_bounded(api.get(PROJECTS, OWNER), 4096)?.is_empty());
            Ok(())
        })
        .await;
        server.abort();
        result?
    }
}
