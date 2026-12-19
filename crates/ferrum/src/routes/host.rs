use crate::auth::Caller;
use crate::routes::error::{ApiError, ApiResult};
use crate::server::AppState;
use axum::extract::{Path, Query, State as Extract};
use axum::http::StatusCode;
use axum::{
    Json, Router,
    routing::{get, post},
};
use ferrum_core::apps::{self, AppError};
use ferrum_core::host::{self, HostStatus};
use ferrum_core::metrics::{self, HOST, POINTS};
use ferrum_core::postgres::connections::{self, Reading};
use ferrum_core::postgres::{self, DbError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MB: f64 = 1024.0 * 1024.0;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/host", get(status))
        .route("/api/host/upgrade-notice/hide", post(hide_upgrade_notice))
        .route("/api/metrics", get(host_metrics))
        .route("/api/apps/{slug}/metrics", get(app_metrics))
        .route(
            "/api/databases/{name}/connections",
            get(database_connections),
        )
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Window {
    range: Option<String>,
}

pub(crate) fn window_secs(range: Option<&str>) -> ApiResult<u64> {
    match range.unwrap_or("24h") {
        "1h" => Ok(3600),
        "24h" => Ok(86_400),
        "7d" => Ok(7 * 86_400),
        other => Err(ApiError::bad_request(format!(
            "range must be 1h, 24h or 7d, not {other}."
        ))),
    }
}

/// The panel's chart shape: `cpu` in percent, `memory` in percent of the host or MB of the app.
#[derive(Serialize)]
pub(crate) struct Series {
    t: Vec<i64>,
    values: BTreeMap<&'static str, Vec<f64>>,
}

fn shaped(series: metrics::Series, memory: impl Fn(f64) -> f64) -> Series {
    let mut values = BTreeMap::new();
    values.insert("cpu", series.values.get("cpu").cloned().unwrap_or_default());
    values.insert(
        "memory",
        series
            .values
            .get("memory_bytes")
            .map(|v| v.iter().map(|b| memory(*b)).collect())
            .unwrap_or_default(),
    );
    Series {
        t: series.t,
        values,
    }
}

async fn status(Extract(app): Extract<AppState>, _: Caller) -> ApiResult<Json<HostStatus>> {
    let build = crate::routes::version::build();
    Ok(Json(
        host::status(&app.db, app.platform.as_ref(), &build, app.gate.release()).await?,
    ))
}

async fn hide_upgrade_notice(Extract(app): Extract<AppState>, _: Caller) -> ApiResult<StatusCode> {
    host::hide_upgrade_notice(&app.db).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn host_metrics(
    Extract(app): Extract<AppState>,
    _: Caller,
    Query(window): Query<Window>,
) -> ApiResult<Json<Series>> {
    let since = window_secs(window.range.as_deref())?;
    Ok(Json(host_series(&app, since).await?))
}

pub(crate) async fn host_series(app: &AppState, since: u64) -> anyhow::Result<Series> {
    let total = app.platform.proc_meminfo()?.total_kb as f64 * 1024.0;
    let series = metrics::series(&app.db, HOST, since, POINTS).await?;
    Ok(shaped(series, |bytes| {
        if total > 0.0 {
            (bytes / total * 1000.0).round() / 10.0
        } else {
            0.0
        }
    }))
}

async fn app_metrics(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(slug): Path<String>,
    Query(window): Query<Window>,
) -> ApiResult<Json<Series>> {
    let found = apps::by_slug(&app.db, &slug)
        .await?
        .ok_or_else(|| ApiError::not_found(AppError::NotFound.to_string()))?;
    let since = window_secs(window.range.as_deref())?;
    Ok(Json(app_series(&app, &found, since).await?))
}

#[derive(Serialize)]
struct RoleConnections {
    role: String,
    owner: bool,
    limit: u32,
    now: Option<Now>,
    points: Vec<Reading>,
}

#[derive(Serialize, Default)]
struct Now {
    busy: u32,
    idle: u32,
}

#[derive(Serialize)]
struct Connections {
    roles: Vec<RoleConnections>,
}

async fn database_connections(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(name): Path<String>,
    Query(window): Query<Window>,
) -> ApiResult<Json<Connections>> {
    let since = window_secs(window.range.as_deref())?;
    let found = postgres::by_name(&app.db, &name)
        .await?
        .ok_or_else(|| ApiError::not_found(DbError::NotFound.to_string()))?;
    let counts = if app.platform.postgres_major_installed().is_some() {
        let platform = app.platform.clone();
        match tokio::task::spawn_blocking(move || connections::now(&*platform))
            .await
            .map_err(anyhow::Error::from)
        {
            Ok(Ok(counts)) => Some(counts),
            Ok(Err(e)) | Err(e) => {
                tracing::warn!(error = %e, database = %found.name, "counting connections now");
                None
            }
        }
    } else {
        Some(Vec::new())
    };
    let mut roles = Vec::with_capacity(found.roles.len());
    for role in found.roles {
        let now = counts.as_ref().map(|counts| {
            counts
                .iter()
                .find(|c| c.database == found.name && c.role == role.name)
                .map_or_else(Now::default, |c| Now {
                    busy: c.busy,
                    idle: c.idle,
                })
        });
        roles.push(RoleConnections {
            points: connections::chart(&app.db, &found.id, &role.name, since).await?,
            role: role.name,
            owner: role.owner,
            limit: role.connection_limit,
            now,
        });
    }
    Ok(Json(Connections { roles }))
}

pub(crate) async fn app_series(
    app: &AppState,
    found: &apps::App,
    since: u64,
) -> anyhow::Result<Series> {
    let series = metrics::series(&app.db, &found.id, since, POINTS).await?;
    Ok(shaped(series, |bytes| (bytes / MB * 10.0).round() / 10.0))
}
