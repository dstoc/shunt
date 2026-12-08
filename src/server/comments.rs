use super::*;
use crate::issue_comments::{
    AppendComment, CommentEditReceipt, CommentHistory, CommentPage, CommentReceipt, CommentTarget,
    EditComment, ListCommentHistory, ListComments,
};
use axum::extract::RawQuery;
use axum::extract::rejection::{JsonRejection, QueryRejection};

pub(super) const BODY_LIMIT: usize = 32 * 1024;

pub(super) async fn append(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    actor: Result<Query<IssueActor>, QueryRejection>,
    body: Result<Json<AppendComment>, JsonRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let actor = issue_actor(actor)?;
    let request = body
        .map(|Json(value)| value)
        .map_err(|_| Error::Invalid("invalid comment request"));
    let result = app
        .change(move |db| match actor {
            Some(scope) => db.append_agent_comment(&key, scope, id, request),
            None => db.append_comment(&key, id, request),
        })
        .await;
    let scope_hint = if actor.is_some() {
        " with the same run_id and execution_id query parameters"
    } else {
        ""
    };
    append_response(result, &format!("/v1/issues/{id}{scope_hint}"))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScopedCommentWrite {
    run_id: Option<Uuid>,
    execution_id: Option<Uuid>,
}

pub(super) async fn append_selected(
    State(app): State<App>,
    Path((project, reference)): Path<(String, String)>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    actor: Result<Query<ScopedCommentWrite>, QueryRejection>,
    body: Result<Json<AppendComment>, JsonRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let Query(actor) =
        actor.map_err(|_| ApiError::Domain(Error::Invalid("invalid comment query")))?;
    let scope = issue_scope(actor.run_id, actor.execution_id)?;
    let integration = Kind::of(&key) == Some(Kind::Integration);
    if (scope.is_none() || integration || Kind::of(&key) == Some(Kind::Owner))
        && raw_query.is_some_and(|query| !query.is_empty())
    {
        return Err(ApiError::Domain(Error::Invalid("invalid comment query")));
    }
    let request = body
        .map(|Json(value)| value)
        .map_err(|_| Error::Invalid("invalid comment request"));
    let hint = if scope.is_some() {
        " with the same run_id and execution_id query parameters"
    } else {
        ""
    };
    let path = if integration {
        format!("/v1/integration/projects/{project}/issues/{reference}/workflow")
    } else {
        format!("/v1/projects/{project}/issues/{reference}{hint}")
    };
    let result = app
        .change(move |db| {
            let target = CommentTarget::Scoped {
                project: &project,
                reference: &reference,
            };
            match scope {
                Some(scope) => db.append_agent_comment(&key, scope, target, request),
                None if integration => {
                    db.append_integration_comment(&key, &project, &reference, request)
                }
                None => db.append_comment(&key, target, request),
            }
        })
        .await;
    append_response(result, &path)
}

fn append_response(
    result: Result<CommentReceipt, ApiError>,
    inspection: &str,
) -> Result<Response, ApiError> {
    match result {
        Ok(receipt) => Ok(Json(receipt).into_response()),
        Err(ApiError::Domain(Error::Conflict("stale issue version"))) => Ok((
            StatusCode::CONFLICT,
            format!("stale issue version. Fetch the current issue with GET {inspection}"),
        )
            .into_response()),
        Err(error) => Err(error),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AgentCommentsQuery {
    #[serde(rename = "run_id")]
    _run_id: Option<Uuid>,
    #[serde(rename = "execution_id")]
    _execution_id: Option<Uuid>,
    after: Option<i64>,
}

#[derive(serde::Serialize, ts_rs::TS)]
struct AgentComment {
    issue_version: i64,
    timestamp: i64,
    body: String,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct AgentCommentPage {
    items: Vec<AgentComment>,
    next_after: Option<i64>,
}

impl From<CommentPage> for AgentCommentPage {
    fn from(page: CommentPage) -> Self {
        Self {
            items: page
                .items
                .into_iter()
                .map(|comment| AgentComment {
                    issue_version: comment.receipt.issue_version,
                    timestamp: comment.timestamp,
                    body: comment.body,
                })
                .collect(),
            next_after: page.next_after,
        }
    }
}

#[derive(serde::Serialize, ts_rs::TS)]
struct IntegrationComment {
    issue_version: i64,
    timestamp: i64,
    body: String,
    revision: i64,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct IntegrationCommentPage {
    items: Vec<IntegrationComment>,
    next_after: Option<i64>,
}

impl From<CommentPage> for IntegrationCommentPage {
    fn from(page: CommentPage) -> Self {
        Self {
            items: page
                .items
                .into_iter()
                .map(|comment| IntegrationComment {
                    issue_version: comment.receipt.issue_version,
                    timestamp: comment.timestamp,
                    body: comment.body,
                    revision: comment.revision,
                })
                .collect(),
            next_after: page.next_after,
        }
    }
}

pub(super) async fn list(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    actor: Result<Query<IssueActor>, QueryRejection>,
    owner: Result<Query<ListComments>, QueryRejection>,
    agent: Result<Query<AgentCommentsQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    list_response(
        app,
        bearer(&headers)?,
        CommentListTarget::Unscoped(id),
        issue_actor(actor)?,
        owner,
        agent,
    )
    .await
}

enum CommentListTarget {
    Unscoped(Uuid),
    Scoped { project: String, reference: String },
}

impl CommentListTarget {
    fn as_target(&self) -> CommentTarget<'_> {
        match self {
            Self::Unscoped(id) => CommentTarget::Unscoped(*id),
            Self::Scoped { project, reference } => CommentTarget::Scoped { project, reference },
        }
    }
}

async fn list_response(
    app: App,
    key: String,
    target: CommentListTarget,
    actor: Option<(Uuid, Uuid)>,
    owner: Result<Query<ListComments>, QueryRejection>,
    agent: Result<Query<AgentCommentsQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let invalid = |_| Error::Invalid("invalid comment list query");
    let page = app
        .db(move |db| match actor {
            Some(scope) => {
                let query = agent
                    .map(|Query(query)| ListComments { after: query.after })
                    .map_err(invalid);
                let page = db.list_comments_for_agent(&key, scope, target.as_target(), query)?;
                Ok(Json(AgentCommentPage::from(page)).into_response())
            }
            None if Kind::of(&key) == Some(Kind::Integration) => {
                let query = owner.map(|Query(query)| query).map_err(invalid);
                let page = db.list_comments_for_integration(&key, target.as_target(), query)?;
                Ok(Json(IntegrationCommentPage::from(page)).into_response())
            }
            None => {
                let query = owner.map(|Query(query)| query).map_err(invalid);
                let page = db.list_comments(&key, target.as_target(), query)?;
                Ok(Json(page).into_response())
            }
        })
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], page).into_response())
}

pub(super) async fn list_selected(
    State(app): State<App>,
    Path((project, reference)): Path<(String, String)>,
    headers: HeaderMap,
    actor: Result<Query<IssueActor>, QueryRejection>,
    owner: Result<Query<ListComments>, QueryRejection>,
    agent: Result<Query<AgentCommentsQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let actor = issue_actor(actor)?;
    if actor.is_some() && Kind::of(&key) == Some(Kind::Owner) {
        return Err(ApiError::Domain(Error::Invalid(
            "invalid comment list query",
        )));
    }
    list_response(
        app,
        key,
        CommentListTarget::Scoped { project, reference },
        actor,
        owner,
        agent,
    )
    .await
}

pub(super) async fn edit(
    State(app): State<App>,
    Path((id, comment)): Path<(Uuid, i64)>,
    raw_query: RawQuery,
    headers: HeaderMap,
    body: Result<Json<EditComment>, JsonRejection>,
) -> Result<Json<CommentEditReceipt>, ApiError> {
    edit_response(
        app,
        CommentListTarget::Unscoped(id),
        comment,
        raw_query,
        headers,
        body,
    )
    .await
}

pub(super) async fn edit_selected(
    State(app): State<App>,
    Path((project, reference, comment)): Path<(String, String, i64)>,
    raw_query: RawQuery,
    headers: HeaderMap,
    body: Result<Json<EditComment>, JsonRejection>,
) -> Result<Json<CommentEditReceipt>, ApiError> {
    edit_response(
        app,
        CommentListTarget::Scoped { project, reference },
        comment,
        raw_query,
        headers,
        body,
    )
    .await
}

async fn edit_response(
    app: App,
    target: CommentListTarget,
    comment: i64,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Result<Json<EditComment>, JsonRejection>,
) -> Result<Json<CommentEditReceipt>, ApiError> {
    let key = bearer(&headers)?;
    if query.is_some_and(|query| !query.is_empty()) {
        return Err(ApiError::Domain(Error::Invalid(
            "invalid comment edit query",
        )));
    }
    let body = body
        .map(|Json(body)| body)
        .map_err(|_| Error::Invalid("invalid comment edit request"));
    Ok(Json(
        app.change(move |db| db.edit_comment(&key, target.as_target(), comment, body))
            .await?,
    ))
}

pub(super) async fn history(
    State(app): State<App>,
    Path((id, comment)): Path<(Uuid, i64)>,
    headers: HeaderMap,
    query: Result<Query<ListCommentHistory>, QueryRejection>,
) -> Result<Response, ApiError> {
    history_response(
        app,
        CommentListTarget::Unscoped(id),
        comment,
        headers,
        query,
    )
    .await
}

pub(super) async fn history_selected(
    State(app): State<App>,
    Path((project, reference, comment)): Path<(String, String, i64)>,
    headers: HeaderMap,
    query: Result<Query<ListCommentHistory>, QueryRejection>,
) -> Result<Response, ApiError> {
    history_response(
        app,
        CommentListTarget::Scoped { project, reference },
        comment,
        headers,
        query,
    )
    .await
}

async fn history_response(
    app: App,
    target: CommentListTarget,
    comment: i64,
    headers: HeaderMap,
    query: Result<Query<ListCommentHistory>, QueryRejection>,
) -> Result<Response, ApiError> {
    let key = bearer(&headers)?;
    let query = query
        .map(|Query(query)| query)
        .map_err(|_| Error::Invalid("invalid comment history query"));
    let page: CommentHistory = app
        .db(move |db| db.comment_history(&key, target.as_target(), comment, query))
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response())
}
