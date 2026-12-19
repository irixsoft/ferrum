use crate::auth::Caller;
use crate::routes::error::{ApiError, ApiResult};
use crate::server::{AppState, Install, Job, JobStatus};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State as Extract};
use axum::http::StatusCode;
use axum::{Json, Router, routing::delete, routing::get, routing::post, routing::put};
use ferrum_core::security::firewall::NewRule;
use ferrum_core::security::{
    self, Firewall, Security, SecurityError, bans, firewall, ssh, updates,
};
use ferrum_core::setup;
use ferrum_platform::{FirewallRule, PlatformError};
use serde::{Deserialize, Serialize};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/security", get(status))
        .route("/api/security/firewall", post(enable_firewall))
        .route(
            "/api/security/firewall/rules",
            post(add_rule).delete(remove_rule),
        )
        .route("/api/security/fail2ban", post(enable_fail2ban))
        .route(
            "/api/security/fail2ban/settings",
            put(save_fail2ban_settings),
        )
        .route("/api/security/updates", post(enable_updates))
        .route("/api/security/bans/{ip}/unban", post(unban))
        .route("/api/security/allowlist", post(allow))
        .route("/api/security/allowlist/{entry}", delete(disallow))
        .route(
            "/api/security/ssh/disable-passwords",
            post(disable_passwords),
        )
}

#[derive(Serialize)]
pub(crate) struct View {
    #[serde(flatten)]
    security: Security,
    jobs: Jobs,
}

#[derive(Serialize)]
struct Jobs {
    firewall: JobStatus,
    fail2ban: JobStatus,
    updates: JobStatus,
}

pub(crate) async fn view(app: &AppState) -> ApiResult<View> {
    let jobs = {
        let jobs = app.hardening.lock().unwrap();
        Jobs {
            firewall: jobs.get(&Job::Firewall).into(),
            fail2ban: jobs.get(&Job::Fail2ban).into(),
            updates: jobs.get(&Job::Updates).into(),
        }
    };
    let security = security::status(&app.db, app.platform.as_ref())
        .await
        .map_err(security_error)?;
    Ok(View { security, jobs })
}

async fn status(Extract(app): Extract<AppState>, _: Caller) -> ApiResult<Json<View>> {
    Ok(Json(view(&app).await?))
}

/// apt takes a minute, so each enable claims its slot, runs on a blocking thread and answers at once.
fn start(
    app: &AppState,
    job: Job,
    what: &str,
    work: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) -> ApiResult<()> {
    app.gate.known()?;
    {
        let mut jobs = app.hardening.lock().unwrap();
        if jobs.get(&job) == Some(&Install::Running) {
            return Err(ApiError::conflict(format!(
                "{what} is already being enabled."
            )));
        }
        jobs.insert(job, Install::Running);
    }
    let slots = app.hardening.clone();
    let gate = app.gate.clone();
    tokio::spawn(async move {
        let outcome = match gate.apt().await {
            Ok((_apt, _)) => match tokio::task::spawn_blocking(work).await {
                Ok(Ok(())) => Install::Idle,
                Ok(Err(e)) => Install::Failed(security_error(e).message),
                Err(e) => Install::Failed(e.to_string()),
            },
            Err(e) => Install::Failed(e.to_string()),
        };
        slots.lock().unwrap().insert(job, outcome);
    });
    Ok(())
}

async fn accepted(app: &AppState) -> ApiResult<(StatusCode, Json<View>)> {
    Ok((StatusCode::ACCEPTED, Json(view(app).await?)))
}

async fn enable_firewall(
    Extract(app): Extract<AppState>,
    caller: Caller,
) -> ApiResult<(StatusCode, Json<View>)> {
    caller.person()?;
    app.gate.known()?;
    let enabled = app
        .platform
        .ufw_status()
        .map_err(|e| security_error(e.into()))?;
    if enabled.is_some() {
        return Err(ApiError::conflict(
            SecurityError::AlreadyEnabled.to_string(),
        ));
    }
    let platform = app.platform.clone();
    start(&app, Job::Firewall, "The firewall", move || {
        firewall::enable(platform.as_ref())
    })?;
    accepted(&app).await
}

async fn add_rule(
    Extract(app): Extract<AppState>,
    caller: Caller,
    body: Result<Json<NewRule>, JsonRejection>,
) -> ApiResult<Json<Firewall>> {
    caller.person()?;
    let Json(rule) = body?;
    let platform = app.platform.clone();
    let firewall = tokio::task::spawn_blocking(move || firewall::add(platform.as_ref(), &rule))
        .await
        .map_err(anyhow::Error::from)?
        .map_err(security_error)?;
    Ok(Json(firewall))
}

async fn remove_rule(
    Extract(app): Extract<AppState>,
    caller: Caller,
    body: Result<Json<FirewallRule>, JsonRejection>,
) -> ApiResult<Json<Firewall>> {
    caller.person()?;
    let Json(rule) = body?;
    let platform = app.platform.clone();
    let firewall = tokio::task::spawn_blocking(move || firewall::remove(platform.as_ref(), &rule))
        .await
        .map_err(anyhow::Error::from)?
        .map_err(security_error)?;
    Ok(Json(firewall))
}

async fn enable_fail2ban(
    Extract(app): Extract<AppState>,
    caller: Caller,
) -> ApiResult<(StatusCode, Json<View>)> {
    caller.person()?;
    let db = app.db.clone();
    let platform = app.platform.clone();
    let runtime = tokio::runtime::Handle::current();
    start(&app, Job::Fail2ban, "fail2ban", move || {
        bans::install(platform.as_ref())?;
        runtime.block_on(bans::turn_on(&db, platform.as_ref()))
    })?;
    accepted(&app).await
}

async fn enable_updates(
    Extract(app): Extract<AppState>,
    caller: Caller,
) -> ApiResult<(StatusCode, Json<View>)> {
    caller.person()?;
    let platform = app.platform.clone();
    start(&app, Job::Updates, "Security updates", move || {
        updates::enable(platform.as_ref())
    })?;
    accepted(&app).await
}

async fn unban(
    Extract(app): Extract<AppState>,
    caller: Caller,
    Path(ip): Path<String>,
) -> ApiResult<StatusCode> {
    caller.person()?;
    bans::unban(app.platform.as_ref(), &ip).map_err(security_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Address {
    ip: String,
}

async fn save_fail2ban_settings(
    Extract(app): Extract<AppState>,
    caller: Caller,
    body: Result<Json<bans::Settings>, JsonRejection>,
) -> ApiResult<Json<View>> {
    caller.person()?;
    let Json(settings) = body?;
    bans::save_settings(&app.db, app.platform.as_ref(), &settings)
        .await
        .map_err(security_error)?;
    Ok(Json(view(&app).await?))
}

async fn allow(
    Extract(app): Extract<AppState>,
    caller: Caller,
    body: Result<Json<Address>, JsonRejection>,
) -> ApiResult<Json<View>> {
    caller.person()?;
    let Json(body) = body?;
    bans::allow(&app.db, app.platform.as_ref(), &body.ip)
        .await
        .map_err(security_error)?;
    Ok(Json(view(&app).await?))
}

async fn disallow(
    Extract(app): Extract<AppState>,
    caller: Caller,
    Path(entry): Path<String>,
) -> ApiResult<Json<View>> {
    caller.person()?;
    bans::disallow(&app.db, app.platform.as_ref(), &entry)
        .await
        .map_err(security_error)?;
    Ok(Json(view(&app).await?))
}

#[derive(Deserialize)]
struct Confirmation {
    name: String,
}

/// Typing the hostname is the confirmation; the keys are checked after, by the core.
async fn disable_passwords(
    Extract(app): Extract<AppState>,
    caller: Caller,
    body: Result<Json<Confirmation>, JsonRejection>,
) -> ApiResult<StatusCode> {
    caller.person()?;
    let Json(body) = body?;
    let hostname = setup::hostname(&app.db).await?.unwrap_or_default();
    if body.name.trim() != hostname {
        return Err(ApiError::bad_request(format!(
            "Type the hostname, {hostname}, to confirm."
        )));
    }
    ssh::disable_passwords(app.platform.as_ref()).map_err(security_error)?;
    Ok(StatusCode::NO_CONTENT)
}

fn security_error(e: anyhow::Error) -> ApiError {
    match e.downcast_ref::<SecurityError>() {
        Some(
            SecurityError::AlreadyEnabled
            | SecurityError::FirewallOff
            | SecurityError::Fail2banOff
            | SecurityError::RuleExists
            | SecurityError::Protected,
        ) => ApiError::conflict(e.to_string()),
        Some(SecurityError::NotBanned(_)) => ApiError::not_found(e.to_string()),
        Some(_) => ApiError::bad_request(e.to_string()),
        None => match e.downcast_ref::<PlatformError>() {
            Some(refused) => ApiError::bad_request(format!("The host refused: {refused}")),
            None => e.into(),
        },
    }
}
