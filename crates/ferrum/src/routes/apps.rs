use crate::auth::Caller;
use crate::routes::error::{ApiError, ApiResult};
use crate::server::AppState;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State as Extract};
use axum::http::StatusCode;
use axum::{Json, Router, routing::get};
use ferrum_core::apps::domains::{self, DomainChange, NewDomain};
use ferrum_core::apps::{self, App, AppChanges, AppError, NewApp, env, packages, provision};
use ferrum_core::deploy::{self, Outcome, maintenance, releases};
use ferrum_core::detect::{self, DetectError, Detected};
use ferrum_core::manifest::{self, FileRecord, TOML_NAME};
use ferrum_core::redis::{self, RedisError};
use ferrum_core::release::ReleaseError;
use ferrum_core::runtime::toolchain;
use ferrum_core::{certs, github, metrics, postgres};
use ferrum_platform::ServiceAction;
use serde::{Deserialize, Serialize};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/apps", get(list).post(create))
        .route("/api/apps/detect", axum::routing::post(inspect))
        .route("/api/apps/{slug}", get(show).patch(update).delete(remove))
        .route("/api/apps/{slug}/env", axum::routing::put(set_env))
        .route("/api/apps/{slug}/labels", axum::routing::patch(set_labels))
        .route("/api/apps/{slug}/packages", get(package_removal))
        .route(
            "/api/apps/{slug}/databases/{name}",
            axum::routing::post(link_database).delete(unlink_database),
        )
        .route(
            "/api/apps/{slug}/redis",
            axum::routing::post(request_redis).delete(release_redis),
        )
        .route(
            "/api/apps/{slug}/certificates",
            axum::routing::post(retry_certificates),
        )
        .route("/api/apps/{slug}/restart", axum::routing::post(restart))
        .route("/api/apps/{slug}/domains", axum::routing::post(add_domain))
        .route(
            "/api/apps/{slug}/domains/{domain}",
            axum::routing::patch(change_domain).delete(remove_domain),
        )
}

const RESTART_WHILE_DEPLOYING: &str =
    "A deploy is running for this application; it restarts by itself when the deploy ends.";

#[derive(Serialize)]
pub(crate) struct Listed {
    #[serde(flatten)]
    app: App,
    status: &'static str,
    never_live: bool,
}

/// What the panel's pill says: the running deploy first, then the maintenance flag, then the
/// unit.
async fn status_of(state: &AppState, app: &App) -> anyhow::Result<&'static str> {
    if deploy::running_for(&state.db, &app.id).await?.is_some() {
        return Ok("building");
    }
    if maintenance::is_on(state.platform.as_ref(), &app.slug) {
        return Ok("maintenance");
    }
    if app.current_release_id.is_none() {
        let failed = deploy::latest_for(&state.db, &app.id)
            .await?
            .is_some_and(|d| d.outcome == Some(Outcome::Failed));
        return Ok(if failed { "failed" } else { "new" });
    }
    let all_up = app
        .command_processes()
        .all(|p| state.platform.service_is_active(&p.unit_name(&app.slug)));
    Ok(if all_up { "live" } else { "stopped" })
}

#[derive(Serialize)]
pub(crate) struct ProcessStatus {
    #[serde(flatten)]
    process: apps::processes::Process,
    active: bool,
    memory_bytes: Option<u64>,
    memory_peak_bytes: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RestartRequest {
    process: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RedisRequest {
    maxmemory_mb: Option<u32>,
}

#[derive(Deserialize)]
struct Inspect {
    repository: String,
    #[serde(rename = "ref")]
    git_ref: String,
    #[serde(default)]
    root: String,
}

#[derive(Deserialize)]
struct Deletion {
    name: String,
    #[serde(default)]
    uninstall: bool,
}

pub(crate) async fn listed(app: &AppState) -> anyhow::Result<Vec<Listed>> {
    let mut listed = Vec::new();
    for found in apps::list(&app.db).await? {
        let status = status_of(app, &found).await?;
        let never_live = found.current_release_id.is_none();
        listed.push(Listed {
            app: found,
            status,
            never_live,
        });
    }
    Ok(listed)
}

async fn list(Extract(app): Extract<AppState>, _: Caller) -> ApiResult<Json<Vec<Listed>>> {
    Ok(Json(listed(&app).await?))
}

async fn inspect(
    Extract(app): Extract<AppState>,
    _: Caller,
    Json(body): Json<Inspect>,
) -> ApiResult<Json<Detected>> {
    if !apps::valid_repository(&body.repository) {
        return Err(ApiError::bad_request(
            "The repository must be named owner/repo.",
        ));
    }
    if !apps::valid_git_ref(&body.git_ref) {
        return Err(ApiError::bad_request(
            "Choose a valid branch, tag or commit.",
        ));
    }
    if !apps::processes::valid_dir(&body.root) {
        return Err(ApiError::bad_request(
            "The root directory is relative to the repository.",
        ));
    }
    detect::inspect(
        &app.github,
        &app.db,
        &body.repository,
        &body.git_ref,
        &body.root,
    )
    .await
    .map(Json)
    .map_err(|e| {
        if e.downcast_ref::<DetectError>().is_some() {
            return ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, e.to_string());
        }
        let message = e.to_string();
        if github::token::user_fixable(&message) {
            return ApiError::unavailable(message);
        }
        if message.starts_with("GitHub has no branch or tag") {
            return ApiError::not_found(message);
        }
        e.into()
    })
}

/// What the tag's ferrum.toml states, `{}` when the tag has none and `None` when it could not
/// be read.
async fn record_at_tag(app: &AppState, new: &NewApp) -> Option<FileRecord> {
    let root = new.root.trim_matches('/');
    let path = match root {
        "" => TOML_NAME.to_string(),
        _ => format!("{root}/{TOML_NAME}"),
    };
    let read = app
        .github
        .file(&app.db, &new.repository, &new.git_ref, &path)
        .await;
    match read.map(|text| text.map(|t| manifest::parse_toml(&t))) {
        Ok(None) => Some(FileRecord::default()),
        Ok(Some(Ok(toml))) => Some(FileRecord::of(&toml)),
        Ok(Some(Err(e))) => {
            tracing::warn!(app = %new.slug, error = %e, "the tag's ferrum.toml could not be read");
            None
        }
        Err(e) => {
            tracing::warn!(app = %new.slug, error = %e, "reading the tag's ferrum.toml");
            None
        }
    }
}

async fn create(
    Extract(app): Extract<AppState>,
    _: Caller,
    Json(mut new): Json<NewApp>,
) -> ApiResult<(StatusCode, Json<apps::App>)> {
    apps::validate(&new).map_err(|e| app_error(e.into()))?;
    if toolchain::find(&app.db, new.toolchain, &new.runtime_version)
        .await?
        .is_none()
    {
        return Err(ApiError::conflict(format!(
            "{} {} is not installed yet.",
            new.toolchain, new.runtime_version
        )));
    }
    if new.follow_repo_file {
        new.file_record = record_at_tag(&app, &new).await;
    }

    let preexisting = packages::install(app.platform.as_ref(), &app.gate, &new.packages)
        .await
        .map_err(|e| match e.downcast_ref::<ReleaseError>() {
            Some(_) => ApiError::conflict(e.to_string()),
            None => ApiError::bad_request(format!("Installing packages failed: {e}")),
        })?;

    let slug = new.slug.clone();
    let created = apps::create(&app.db, new).await.map_err(app_error)?;
    packages::record(&app.db, &created.packages, &preexisting).await?;
    if let Err(e) = provision::provision(&app.db, app.platform.as_ref(), &created).await {
        apps::delete(&app.db, &slug).await?;
        return Err(ApiError::bad_request(format!(
            "The host could not be prepared: {e:#}"
        )));
    }
    if let Err(e) = app.github.follow(&app.db, &created).await {
        tracing::warn!(app = %created.slug, error = ?e, "following the app's repository");
    }
    app.issue_certificates_later(created.clone());
    Ok((StatusCode::CREATED, Json(created)))
}

async fn show(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(slug): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let found = find(&app, &slug).await?;
    Ok(Json(detail(&app, &found).await?))
}

/// Everything the panel's app page reads: env *keys*, never values.
pub(crate) async fn detail(app: &AppState, found: &App) -> anyhow::Result<serde_json::Value> {
    let databases = postgres::names_for(&app.db, &found.id).await?;
    let instance = redis::for_app(&app.db, &found.id).await?;
    let managed = env::managed_for(&app.db, found).await?;
    let managed_keys = managed.keys();
    let entries: Vec<_> = env::entries(&app.db, &found.id)
        .await?
        .into_iter()
        .filter(|e| e.set || !managed_keys.contains(&e.key))
        .collect();
    let current = match &found.current_release_id {
        Some(id) => releases::by_id(&app.db, id).await?,
        None => None,
    };
    let status = status_of(app, found).await?;
    let certificates = certs::statuses(&app.db, app.platform.as_ref(), found).await?;
    let mut processes = Vec::with_capacity(found.processes.len());
    let mut memory = None;
    let mut peak = None;
    for process in &found.processes {
        let (active, stats) = if process.is_command() {
            let unit = process.unit_name(&found.slug);
            (
                app.platform.service_is_active(&unit),
                app.platform.cgroup_stats(&unit)?,
            )
        } else {
            (false, None)
        };
        if let Some(s) = &stats {
            memory = Some(memory.unwrap_or(0) + s.memory_current);
            peak = Some(peak.unwrap_or(0) + s.memory_peak);
        }
        processes.push(ProcessStatus {
            process: process.clone(),
            active,
            memory_bytes: stats.as_ref().map(|s| s.memory_current),
            memory_peak_bytes: stats.as_ref().map(|s| s.memory_peak),
        });
    }
    let cpu_pct = match memory {
        Some(_) => Some(
            metrics::latest(&app.db, &found.id)
                .await?
                .map(|s| s.cpu_pct)
                .unwrap_or(0.0),
        ),
        None => None,
    };
    let mut value = serde_json::to_value(found)?;
    value["processes"] = serde_json::to_value(processes)?;
    value["memory_bytes"] = memory.into();
    value["memory_peak_bytes"] = peak.into();
    value["cpu_pct"] = cpu_pct.into();
    value["env"] = serde_json::to_value(entries)?;
    value["deployed"] = serde_json::Value::Bool(current.is_some());
    value["current_release"] = serde_json::to_value(current)?;
    value["status"] = serde_json::Value::String(status.into());
    value["never_live"] = serde_json::Value::Bool(found.current_release_id.is_none());
    value["certificates"] = serde_json::to_value(certificates)?;
    value["databases"] = serde_json::to_value(databases)?;
    value["redis"] = serde_json::to_value(instance)?;
    value["managed"] = serde_json::to_value(managed.keys())?;
    value["managed_vars"] = serde_json::to_value(managed.labels())?;
    Ok(value)
}

async fn retry_certificates(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(slug): Path<String>,
) -> ApiResult<StatusCode> {
    let found = find(&app, &slug).await?;
    if found.domains.is_empty() {
        return Err(ApiError::bad_request(
            "Add a domain under Configuration first.",
        ));
    }
    certs::retry_now(&app.db, &found).await?;
    app.issue_certificates_later(found);
    Ok(StatusCode::ACCEPTED)
}

async fn add_domain(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(slug): Path<String>,
    Json(new): Json<NewDomain>,
) -> ApiResult<Json<App>> {
    let found = find(&app, &slug).await?;
    let list = domains::put(&found.domains, new);
    Ok(Json(apply_domains(&app, &slug, list).await?))
}

async fn change_domain(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path((slug, domain)): Path<(String, String)>,
    Json(change): Json<DomainChange>,
) -> ApiResult<Json<App>> {
    let found = find(&app, &slug).await?;
    let list = domains::change(&found.domains, &domain, change).map_err(|e| app_error(e.into()))?;
    Ok(Json(apply_domains(&app, &slug, list).await?))
}

async fn remove_domain(
    Extract(app): Extract<AppState>,
    caller: Caller,
    Path((slug, domain)): Path<(String, String)>,
) -> ApiResult<Json<App>> {
    caller.person()?;
    let found = find(&app, &slug).await?;
    let list = domains::remove(&found.domains, &domain).map_err(|e| app_error(e.into()))?;
    Ok(Json(apply_domains(&app, &slug, list).await?))
}

pub(crate) async fn apply_domains(
    app: &AppState,
    slug: &str,
    list: Vec<NewDomain>,
) -> ApiResult<App> {
    let changes = AppChanges {
        domains: Some(list),
        ..AppChanges::default()
    };
    apply(app, slug, changes).await
}

async fn restart(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(slug): Path<String>,
    body: String,
) -> ApiResult<StatusCode> {
    let found = find(&app, &slug).await?;
    let request: RestartRequest = if body.trim().is_empty() {
        RestartRequest::default()
    } else {
        serde_json::from_str(&body).map_err(|e| ApiError::bad_request(e.to_string()))?
    };
    restart_unit(&app, &found, request.process.as_deref()).await?;
    Ok(StatusCode::ACCEPTED)
}

/// Restarts one named process, or every process when none is named.
pub(crate) async fn restart_unit(
    app: &AppState,
    found: &App,
    process: Option<&str>,
) -> ApiResult<()> {
    let targets: Vec<&apps::processes::Process> = match process {
        Some(name) => match found.process(name) {
            Some(p) if p.is_command() => vec![p],
            Some(_) => {
                return Err(ApiError::bad_request(format!(
                    "{name} is a folder and has nothing to restart."
                )));
            }
            None => {
                return Err(ApiError::not_found(format!(
                    "{} has no process named {name}.",
                    found.slug
                )));
            }
        },
        None => found.command_processes().collect(),
    };
    if targets.is_empty() {
        return Err(ApiError::bad_request(
            "This application only serves folders and has nothing to restart.",
        ));
    }
    if deploy::running_for(&app.db, &found.id).await?.is_some() {
        return Err(ApiError::conflict(RESTART_WHILE_DEPLOYING));
    }
    if found.current_release_id.is_none() {
        return Err(ApiError::conflict(format!(
            "{} has not been deployed yet; there is nothing to restart.",
            found.slug
        )));
    }
    for target in targets {
        app.platform
            .service(ServiceAction::Restart, &target.unit_name(&found.slug))
            .map_err(|e| ApiError::bad_request(format!("The host refused the restart: {e}")))?;
    }
    Ok(())
}

pub(crate) async fn find(app: &AppState, slug: &str) -> ApiResult<apps::App> {
    apps::by_slug(&app.db, slug)
        .await?
        .ok_or_else(|| ApiError::not_found(AppError::NotFound.to_string()))
}

async fn link_database(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path((slug, name)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let found = find(&app, &slug).await?;
    postgres::link_with_labels(&app.db, app.platform.as_ref(), &found, &name, None)
        .await
        .map_err(crate::routes::databases::db_error)?;
    provision::write_env(&app.db, app.platform.as_ref(), &found).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_labels(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(slug): Path<String>,
    Json(changes): Json<env::LabelChanges>,
) -> ApiResult<StatusCode> {
    let found = find(&app, &slug).await?;
    env::set_labels(&app.db, &found, &changes)
        .await
        .map_err(crate::routes::databases::db_error)?;
    for name in postgres::names_for(&app.db, &found.id).await? {
        crate::routes::databases::rewrite_linked(&app, &name).await?;
    }
    provision::write_env(&app.db, app.platform.as_ref(), &found).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn unlink_database(
    Extract(app): Extract<AppState>,
    caller: Caller,
    Path((slug, name)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    caller.person()?;
    let found = find(&app, &slug).await?;
    let done = postgres::unlink(&app.db, &found.id, &name)
        .await
        .map_err(crate::routes::databases::db_error)?;
    if !done {
        return Err(ApiError::not_found(format!(
            "{name} is not linked to {slug}."
        )));
    }
    provision::write_env(&app.db, app.platform.as_ref(), &found).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn request_redis(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(slug): Path<String>,
    body: String,
) -> ApiResult<(StatusCode, Json<redis::Instance>)> {
    let found = find(&app, &slug).await?;
    let request: RedisRequest = if body.trim().is_empty() {
        RedisRequest::default()
    } else {
        serde_json::from_str(&body).map_err(|e| ApiError::bad_request(e.to_string()))?
    };
    let maxmemory_mb = request.maxmemory_mb.unwrap_or(redis::DEFAULT_MAXMEMORY_MB);
    {
        let (_apt, release) = app.gate.apt().await?;
        redis::ensure_installed(app.platform.as_ref(), release)
            .map_err(|e| ApiError::bad_request(format!("Installing Redis failed: {e}")))?;
    }
    let instance = redis::request(&app.db, app.platform.as_ref(), &found, maxmemory_mb)
        .await
        .map_err(|e| match e.downcast_ref::<RedisError>() {
            Some(RedisError::Exists(_)) => ApiError::conflict(e.to_string()),
            Some(RedisError::Invalid) => ApiError::bad_request(e.to_string()),
            None => ApiError::bad_request(format!("The host could not start Redis: {e:#}")),
        })?;
    provision::write_env(&app.db, app.platform.as_ref(), &found).await?;
    Ok((StatusCode::CREATED, Json(instance)))
}

async fn release_redis(
    Extract(app): Extract<AppState>,
    caller: Caller,
    Path(slug): Path<String>,
) -> ApiResult<StatusCode> {
    caller.person()?;
    let found = find(&app, &slug).await?;
    if !redis::release(&app.db, app.platform.as_ref(), &found).await? {
        return Err(ApiError::not_found(format!(
            "{slug} has no Redis instance."
        )));
    }
    provision::write_env(&app.db, app.platform.as_ref(), &found).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn update(
    Extract(app): Extract<AppState>,
    caller: Caller,
    Path(slug): Path<String>,
    Json(changes): Json<AppChanges>,
) -> ApiResult<Json<apps::App>> {
    if let Some(list) = &changes.domains {
        let found = find(&app, &slug).await?;
        if found
            .domains
            .iter()
            .any(|d| !list.iter().any(|n| n.domain == d.domain))
        {
            caller.person()?;
        }
    }
    Ok(Json(apply(&app, &slug, changes).await?))
}

/// Packages first, then the row, then the host; certificates follow in the background. A
/// package dropped from the list is uninstalled unless another app lists it or the host had it.
pub(crate) async fn apply(app: &AppState, slug: &str, changes: AppChanges) -> ApiResult<App> {
    let current = find(app, slug).await?;
    apps::refuse_locked(&current, &changes).map_err(|e| app_error(e.into()))?;
    let kind = changes.toolchain.unwrap_or(current.toolchain);
    let version = changes
        .runtime_version
        .as_deref()
        .unwrap_or(&current.runtime_version);
    if (kind != current.toolchain || version != current.runtime_version)
        && toolchain::find(&app.db, kind, version).await?.is_none()
    {
        return Err(ApiError::conflict(format!(
            "{kind} {version} is not installed yet."
        )));
    }
    let mut preexisting = Vec::new();
    let mut dropped = None;
    if let Some(packages) = &changes.packages {
        if let Some(bad) = packages.iter().find(|p| !detect::valid_package(p)) {
            return Err(ApiError::bad_request(packages::unknown(bad)));
        }
        preexisting = packages::install(app.platform.as_ref(), &app.gate, packages)
            .await
            .map_err(|e| match e.downcast_ref::<ReleaseError>() {
                Some(_) => ApiError::conflict(e.to_string()),
                None => ApiError::bad_request(format!("Installing packages failed: {e}")),
            })?;
        let gone: Vec<String> = current
            .packages
            .iter()
            .filter(|p| !packages.contains(p))
            .cloned()
            .collect();
        if !gone.is_empty() {
            let removal = packages::removal(&app.db, &current, &gone).await?;
            if !removal.removable.is_empty() {
                app.gate.known()?;
            }
            dropped = Some(removal);
        }
    }
    let updated = apps::update(&app.db, slug, changes)
        .await
        .map_err(app_error)?;
    let added: Vec<String> = updated
        .packages
        .iter()
        .filter(|p| !current.packages.contains(p))
        .cloned()
        .collect();
    packages::record(&app.db, &added, &preexisting).await?;
    if let Some(removal) = &dropped {
        packages::uninstall(&app.db, app.platform.as_ref(), &app.gate, removal)
            .await
            .map_err(|e| match e.downcast_ref::<ReleaseError>() {
                Some(_) => ApiError::conflict(e.to_string()),
                None => ApiError::bad_request(format!("Uninstalling packages failed: {e:#}")),
            })?;
        tracing::info!(app = slug, ?removal, "packages dropped from the app");
    }
    provision::reprovision(&app.db, app.platform.as_ref(), &updated)
        .await
        .map_err(|e| ApiError::bad_request(format!("The host refused the change: {e:#}")))?;
    app.issue_certificates_later(updated.clone());
    Ok(updated)
}

async fn remove(
    Extract(app): Extract<AppState>,
    caller: Caller,
    Path(slug): Path<String>,
    body: Result<Json<Deletion>, JsonRejection>,
) -> ApiResult<StatusCode> {
    caller.person()?;
    let Json(body) = body?;
    let found = find(&app, &slug).await?;
    if body.name.trim() != found.name {
        return Err(ApiError::bad_request(
            "Type the application's name exactly to delete it.",
        ));
    }
    let removal = match body.uninstall {
        true => {
            let removal = packages::removal(&app.db, &found, &found.packages).await?;
            if !removal.removable.is_empty() {
                app.gate.known()?;
            }
            Some(removal)
        }
        false => None,
    };
    provision::deprovision(&app.db, app.platform.as_ref(), &found).await?;
    apps::delete(&app.db, &slug).await?;
    if let Some(removal) = &removal {
        packages::uninstall(&app.db, app.platform.as_ref(), &app.gate, removal)
            .await
            .map_err(|e| match e.downcast_ref::<ReleaseError>() {
                Some(_) => ApiError::conflict(e.to_string()),
                None => ApiError::bad_request(format!(
                    "The app is gone, but uninstalling its packages failed: {e:#}"
                )),
            })?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn package_removal(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(slug): Path<String>,
) -> ApiResult<Json<packages::Removal>> {
    let found = find(&app, &slug).await?;
    Ok(Json(
        packages::removal(&app.db, &found, &found.packages).await?,
    ))
}

async fn set_env(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(slug): Path<String>,
    Json(vars): Json<Vec<env::EnvChange>>,
) -> ApiResult<StatusCode> {
    let found = find(&app, &slug).await?;
    replace_env(&app, &found, &vars).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn replace_env(
    app: &AppState,
    found: &App,
    vars: &[env::EnvChange],
) -> ApiResult<()> {
    env::replace(&app.db, &found.id, vars)
        .await
        .map_err(app_error)?;
    provision::write_env(&app.db, app.platform.as_ref(), found).await?;
    Ok(())
}

fn app_error(e: anyhow::Error) -> ApiError {
    match e.downcast_ref::<AppError>() {
        Some(AppError::SlugTaken(_) | AppError::Locked { .. }) => ApiError::conflict(e.to_string()),
        Some(AppError::NotFound) | Some(AppError::DomainNotFound(_)) => {
            ApiError::not_found(e.to_string())
        }
        Some(AppError::Invalid(_)) | Some(AppError::NoProcess) => {
            ApiError::bad_request(e.to_string())
        }
        None => e.into(),
    }
}
