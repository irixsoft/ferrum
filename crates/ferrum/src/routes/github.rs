use crate::auth::Caller;
use crate::routes::error::{ApiError, ApiResult};
use crate::server::AppState;
use axum::body::Bytes;
use axum::extract::{Path, Query, State as Extract};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Json, Router, routing::get};
use ferrum_core::github::{self, manifest};
use ferrum_core::setup;
use serde::{Deserialize, Serialize};

const SETTINGS: &str = "/settings";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/github/connect", axum::routing::post(connect))
        .route("/api/github/status", get(status))
        .route("/api/github/repos", get(repos))
        .route("/api/github/repos/{owner}/{repo}/tags", get(tags))
        .route("/api/github/{app_id}", axum::routing::delete(remove))
}

pub fn public_router() -> Router<AppState> {
    Router::new().route("/api/github/callback", get(callback))
}

#[derive(Deserialize, Default)]
struct Connect {
    organization: Option<String>,
}

#[derive(Serialize)]
struct Handoff {
    manifest: serde_json::Value,
    state: String,
    action: String,
}

#[derive(Serialize)]
struct Status {
    connected: bool,
    connections: Vec<github::Connection>,
}

#[derive(Deserialize)]
struct Callback {
    code: Option<String>,
    state: Option<String>,
}

/// The body is optional: the personal App needs nothing, an organisation names itself.
async fn connect(
    Extract(app): Extract<AppState>,
    caller: Caller,
    body: Bytes,
) -> ApiResult<Json<Handoff>> {
    caller.person()?;
    let wanted: Connect = if body.trim_ascii().is_empty() {
        Connect::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("The request could not be read: {e}")))?
    };
    let organization = wanted
        .organization
        .as_deref()
        .map(str::trim)
        .filter(|o| !o.is_empty());
    if let Some(org) = organization
        && !manifest::valid_organization(org)
    {
        return Err(ApiError::bad_request(
            "An organisation is its GitHub login: letters, digits and hyphens.",
        ));
    }
    let hostname = setup::hostname(&app.db)
        .await?
        .ok_or_else(|| ApiError::unavailable("This server has not finished setup yet."))?;

    let value = manifest::issue_state(&app.db).await?;
    Ok(Json(Handoff {
        manifest: manifest::manifest(&hostname, organization),
        action: manifest::action(&value, organization),
        state: value,
    }))
}

enum Failed {
    NoCode,
    Expired,
    Refused,
    Server(ApiError),
}

impl From<anyhow::Error> for Failed {
    fn from(e: anyhow::Error) -> Self {
        Failed::Server(e.into())
    }
}

async fn callback(Extract(app): Extract<AppState>, Query(query): Query<Callback>) -> Response {
    let reason = match exchange(&app, query).await {
        Ok(()) => return Redirect::to(&format!("{SETTINGS}?github=connected")).into_response(),
        Err(Failed::Server(e)) => return e.into_response(),
        Err(Failed::NoCode) => "no-code",
        Err(Failed::Expired) => "expired",
        Err(Failed::Refused) => "refused",
    };
    Redirect::to(&format!("{SETTINGS}?github=failed&reason={reason}")).into_response()
}

async fn exchange(app: &AppState, query: Callback) -> Result<(), Failed> {
    let state = query.state.unwrap_or_default();
    let code = query.code.filter(|c| !c.is_empty()).ok_or(Failed::NoCode)?;
    if !manifest::valid_code(&code) {
        return Err(Failed::Refused);
    }

    if !manifest::consume_state(&app.db, &state).await? {
        return Err(Failed::Expired);
    }

    let connection = app.github.exchange(&code).await.map_err(|e| {
        tracing::error!(error = ?e, "the manifest exchange failed");
        Failed::Refused
    })?;
    github::save(&app.db, connection).await?;
    app.github.forget();
    Ok(())
}

async fn status(Extract(app): Extract<AppState>, _: Caller) -> ApiResult<Json<Status>> {
    let connections = github::load_all(&app.db).await?;
    Ok(Json(Status {
        connected: !connections.is_empty(),
        connections,
    }))
}

async fn repos(
    Extract(app): Extract<AppState>,
    _: Caller,
) -> ApiResult<Json<Vec<github::repos::Repo>>> {
    app.github.repos(&app.db).await.map(Json).map_err(reachable)
}

async fn tags(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path((owner, repo)): Path<(String, String)>,
) -> ApiResult<Json<Vec<github::refs::Tag>>> {
    let repository = format!("{owner}/{repo}");
    if !ferrum_core::apps::valid_repository(&repository) {
        return Err(ApiError::bad_request(
            "The repository must be named owner/repo.",
        ));
    }
    app.github
        .tags(&app.db, &repository)
        .await
        .map(Json)
        .map_err(reachable)
}

/// "Not connected" and "not installed" are the user's to fix, so they must survive as a sentence
/// rather than collapsing into a 500.
pub(crate) fn reachable(e: anyhow::Error) -> ApiError {
    let message = format!("{e}");
    if github::token::user_fixable(&message) {
        return ApiError::unavailable(message);
    }
    e.into()
}

async fn remove(
    Extract(app): Extract<AppState>,
    caller: Caller,
    Path(app_id): Path<i64>,
) -> ApiResult<StatusCode> {
    caller.person()?;
    if !github::disconnect(&app.db, app_id).await? {
        return Err(ApiError::not_found("No such connection."));
    }
    app.github.forget();
    Ok(StatusCode::NO_CONTENT)
}
