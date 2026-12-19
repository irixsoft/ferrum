use crate::auth::Caller;
use crate::routes::error::{ApiError, ApiResult};
use crate::server::{AppState, Install, JobStatus};
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Path, Request, State as Extract};
use axum::http::StatusCode;
use axum::{Json, Router, routing::get};
use ferrum_core::apps::env::{self, Origin};
use ferrum_core::apps::{self, provision};
use ferrum_core::postgres::restore::{self, Format, Staged};
use ferrum_core::postgres::{self, Database, DbError, NewDatabase, NewRole, Role};
use ferrum_core::{redis, setup};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::PermissionsExt;
use tokio::io::AsyncWriteExt;
use tokio_stream::StreamExt;

pub const NOT_INSTALLED: &str = "PostgreSQL is not installed yet.";

const DISK_HEADROOM: u64 = 256 * 1024 * 1024;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/postgres", get(status))
        .route("/api/postgres/install", axum::routing::post(install))
        .route("/api/postgres/extensions", get(extensions))
        .route("/api/databases", get(list).post(create))
        .route("/api/databases/{name}", get(show).delete(remove))
        .route(
            "/api/databases/{name}/extensions",
            axum::routing::post(enable_extension),
        )
        .route(
            "/api/databases/{name}/restore",
            axum::routing::post(create_from_dump).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/databases/{name}/roles",
            get(list_roles).post(create_role),
        )
        .route(
            "/api/databases/{name}/roles/{role}",
            axum::routing::delete(remove_role),
        )
        .route(
            "/api/databases/{name}/roles/{role}/rotate",
            axum::routing::post(rotate_role),
        )
        .route(
            "/api/databases/{name}/roles/{role}/url",
            axum::routing::post(role_url),
        )
        .route("/api/redis", get(redis_list))
}

const PEOPLE_ONLY: &str = "Only a signed-in person can read a role's URL; API tokens cannot.";

#[derive(Serialize)]
pub(crate) struct Listed {
    #[serde(flatten)]
    database: Database,
    restore: JobStatus,
}

fn restore_status(app: &AppState, name: &str) -> JobStatus {
    app.restores.lock().unwrap().get(name).into()
}

#[derive(Serialize)]
struct Status {
    installed: bool,
    major: Option<u32>,
    installing: bool,
    error: Option<String>,
    tunnel: String,
    tunnel_user: String,
}

#[derive(Deserialize)]
struct Create {
    #[serde(flatten)]
    database: NewDatabase,
    app_slug: Option<String>,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

async fn status_of(app: &AppState) -> ApiResult<Status> {
    let pinned = postgres::major(&app.db).await?;
    let present = app.platform.postgres_major_installed();
    let (installing, error) = match &*app.postgres_install.lock().unwrap() {
        Install::Idle => (false, None),
        Install::Running => (true, None),
        Install::Failed(e) => (false, Some(e.clone())),
    };
    let hostname = setup::hostname(&app.db).await?.unwrap_or_default();
    let tunnel_user = setup::tunnel_user(&app.db).await?.unwrap_or_default();
    let login = if tunnel_user.is_empty() {
        "<user>"
    } else {
        &tunnel_user
    };
    Ok(Status {
        installed: present.is_some(),
        major: pinned.or(present),
        installing,
        error,
        tunnel: postgres::tunnel_command(&hostname, login),
        tunnel_user,
    })
}

async fn status(Extract(app): Extract<AppState>, _: Caller) -> ApiResult<Json<Status>> {
    Ok(Json(status_of(&app).await?))
}

/// One psql query, so it is its own route rather than part of the polled status.
async fn extensions(Extract(app): Extract<AppState>, _: Caller) -> ApiResult<Json<Vec<String>>> {
    if app.platform.postgres_major_installed().is_none() {
        return Err(ApiError::conflict(NOT_INSTALLED));
    }
    let names = postgres::available(app.platform.as_ref()).map_err(|e| db_error(e.into()))?;
    Ok(Json(names))
}

/// apt takes a minute, so the install runs in the background and the status reports on it.
async fn install(
    Extract(app): Extract<AppState>,
    _: Caller,
) -> ApiResult<(StatusCode, Json<Status>)> {
    app.gate.known()?;
    let started = {
        let mut state = app.postgres_install.lock().unwrap();
        if *state == Install::Running {
            false
        } else {
            *state = Install::Running;
            true
        }
    };
    if started {
        let task = app.clone();
        tokio::spawn(async move {
            let result = match task.gate.apt().await {
                Ok((_apt, release)) => {
                    postgres::ensure_installed(&task.db, task.platform.as_ref(), release).await
                }
                Err(e) => Err(e.into()),
            };
            *task.postgres_install.lock().unwrap() = match result {
                Ok(_) => Install::Idle,
                Err(e) => Install::Failed(e.to_string()),
            };
        });
    }
    Ok((StatusCode::ACCEPTED, Json(status_of(&app).await?)))
}

async fn list(Extract(app): Extract<AppState>, _: Caller) -> ApiResult<Json<Vec<Listed>>> {
    Ok(Json(listed(&app).await?))
}

pub(crate) async fn listed(app: &AppState) -> ApiResult<Vec<Listed>> {
    Ok(postgres::list(&app.db, app.platform.as_ref())
        .await?
        .into_iter()
        .map(|database| Listed {
            restore: restore_status(app, &database.name),
            database,
        })
        .collect())
}

async fn create(
    Extract(app): Extract<AppState>,
    _: Caller,
    Json(body): Json<Create>,
) -> ApiResult<(StatusCode, Json<Database>)> {
    let created = create_database(&app, body.database, body.app_slug.as_deref()).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

pub(crate) async fn create_database(
    app: &AppState,
    new: NewDatabase,
    app_slug: Option<&str>,
) -> ApiResult<Database> {
    if app.platform.postgres_major_installed().is_none() {
        return Err(ApiError::conflict(NOT_INSTALLED));
    }
    let linked_app = match app_slug {
        Some(slug) => Some(
            apps::by_slug(&app.db, slug)
                .await?
                .ok_or_else(|| ApiError::not_found("No such application."))?,
        ),
        None => None,
    };
    let label = new.env_label.clone();
    let _apt = if !postgres::missing_extension_packages(app.platform.as_ref(), &new.extensions)
        .map_err(anyhow::Error::from)?
        .is_empty()
    {
        Some(app.gate.apt().await?)
    } else {
        None
    };
    let created = postgres::create(&app.db, app.platform.as_ref(), new)
        .await
        .map_err(db_error)?;
    drop(_apt);
    if let Some(target) = linked_app {
        postgres::link_with_labels(&app.db, app.platform.as_ref(), &target, &created.name, None)
            .await?;
        if label.is_some() {
            postgres::set_link_label(&app.db, &target.id, &created.name, label.as_deref())
                .await
                .map_err(db_error)?;
        }
        provision::write_env(&app.db, app.platform.as_ref(), &target).await?;
        return Ok(postgres::by_name(&app.db, &created.name)
            .await?
            .unwrap_or(created));
    }
    Ok(created)
}

async fn show(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(name): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    Ok(Json(detail(&app, &name).await?))
}

/// The URL carries `<password>` where the secret goes; the real one is only ever in `.env`.
pub(crate) async fn detail(app: &AppState, name: &str) -> ApiResult<serde_json::Value> {
    let found = postgres::list(&app.db, app.platform.as_ref())
        .await?
        .into_iter()
        .find(|d| d.name == name)
        .ok_or_else(|| ApiError::not_found(DbError::NotFound.to_string()))?;
    let mut labels = Vec::new();
    for slug in &found.linked_apps {
        let Some(linked) = apps::by_slug(&app.db, slug).await? else {
            continue;
        };
        for label in env::managed_for(&app.db, &linked).await?.labels() {
            let ours = match &label.origin {
                Origin::Owner { database } | Origin::Role { database, .. } => database == name,
                Origin::Redis => false,
            };
            if ours {
                labels.push(serde_json::json!({ "app": slug, "label": label }));
            }
        }
    }
    let mut value = serde_json::to_value(&found).map_err(anyhow::Error::from)?;
    value["url_hint"] =
        serde_json::Value::String(postgres::url(&found.name, &found.role, "<password>"));
    value["labels"] = serde_json::Value::Array(labels);
    value["restore"] =
        serde_json::to_value(restore_status(app, name)).map_err(anyhow::Error::from)?;
    Ok(value)
}

#[derive(Deserialize)]
struct FromDump {
    connection_limit: Option<u32>,
    app_slug: Option<String>,
    extensions: Option<String>,
}

/// Creates `{name}` from the uploaded dump: the dump is streamed to disk and refused early —
/// five bytes for a gzip, the first byte past the free space — then read for the extensions it
/// needs, which the superuser turns on with the picked ones before the load runs as the role.
async fn create_from_dump(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(name): Path<String>,
    axum::extract::Query(params): axum::extract::Query<FromDump>,
    request: Request,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    if app.platform.postgres_major_installed().is_none() {
        return Err(ApiError::conflict(NOT_INSTALLED));
    }
    if !postgres::valid_name(&name) {
        return Err(ApiError::bad_request(
            "A database name is 1 to 63 characters of lowercase letters, digits and underscores, starting with a letter.",
        ));
    }
    if postgres::by_name(&app.db, &name).await?.is_some() {
        return Err(ApiError::conflict(DbError::Taken(name).to_string()));
    }
    let staged = Staged::new(&app.db.data_dir, &name);
    let format = receive(&app, &name, &staged, request.into_body()).await?;

    let platform = app.platform.clone();
    let (staged, prepared) = tokio::task::spawn_blocking(move || {
        let prepared = restore::prepare(platform.as_ref(), &staged, format);
        (staged, prepared)
    })
    .await
    .map_err(anyhow::Error::from)?;
    let prepared = prepared.map_err(db_error)?;
    let mut extensions: Vec<String> = params
        .extensions
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(String::from)
        .collect();
    for ext in prepared.extensions {
        if !extensions.contains(&ext) {
            extensions.push(ext);
        }
    }
    let db = create_database(
        &app,
        NewDatabase {
            name: name.clone(),
            connection_limit: params.connection_limit,
            extensions,
            env_label: None,
        },
        params.app_slug.as_deref(),
    )
    .await?;

    app.restores
        .lock()
        .unwrap()
        .insert(name.clone(), Install::Running);
    let task = app.clone();
    let database = name.clone();
    tokio::spawn(async move {
        let result = async {
            let password = postgres::roles::owner_password(&task.db, &db).await?;
            let platform = task.platform.clone();
            let loaded = db.clone();
            tokio::task::spawn_blocking(move || {
                let result = restore::load(
                    platform.as_ref(),
                    &loaded,
                    &password,
                    &staged,
                    format,
                    prepared.list.as_deref(),
                );
                drop(staged);
                result
            })
            .await??;
            postgres::roles::regrant(&task.db, task.platform.as_ref(), &db).await
        }
        .await;
        let outcome = match result {
            Ok(()) => Install::Idle,
            Err(e) => Install::Failed(e.to_string()),
        };
        task.restores.lock().unwrap().insert(database, outcome);
    });
    Ok((StatusCode::CREATED, Json(detail(&app, &name).await?)))
}

async fn receive(app: &AppState, name: &str, staged: &Staged, body: Body) -> ApiResult<Format> {
    std::fs::create_dir_all(&staged.dir).map_err(anyhow::Error::from)?;
    std::fs::set_permissions(&staged.dir, std::fs::Permissions::from_mode(0o700))
        .map_err(anyhow::Error::from)?;
    let free = app
        .platform
        .disk_free_bytes(&app.db.data_dir)
        .map_err(anyhow::Error::from)?;
    let budget = free.saturating_sub(DISK_HEADROOM);
    let mut file = match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged.path)
        .await
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(ApiError::conflict(format!(
                "A dump for {name} is still being uploaded; wait for it to finish or pick another name."
            )));
        }
        Err(e) => return Err(anyhow::Error::from(e).into()),
    };
    staged.claim();

    let mut stream = body.into_data_stream();
    let mut head = Vec::with_capacity(restore::SNIFF_LEN);
    let mut written = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| ApiError::bad_request(format!("The upload stopped early: {e}")))?;
        if head.len() < restore::SNIFF_LEN {
            let take = chunk.len().min(restore::SNIFF_LEN - head.len());
            head.extend_from_slice(&chunk[..take]);
            if head.len() == restore::SNIFF_LEN {
                restore::sniff(&head).map_err(|e| db_error(e.into()))?;
            }
        }
        written += chunk.len() as u64;
        if written > budget {
            return Err(ApiError::new(
                StatusCode::INSUFFICIENT_STORAGE,
                format!(
                    "That dump does not fit: {} MB free on this server.",
                    free / (1024 * 1024)
                ),
            ));
        }
        file.write_all(&chunk).await.map_err(anyhow::Error::from)?;
    }
    file.flush().await.map_err(anyhow::Error::from)?;
    restore::sniff(&head).map_err(|e| db_error(e.into()))
}

async fn remove(
    Extract(app): Extract<AppState>,
    caller: Caller,
    Path(name): Path<String>,
    body: Result<Json<Named>, JsonRejection>,
) -> ApiResult<StatusCode> {
    caller.person()?;
    let Json(body) = body?;
    if body.name.trim() != name {
        return Err(ApiError::bad_request(
            "Type the database's name exactly to delete it.",
        ));
    }
    postgres::delete(&app.db, app.platform.as_ref(), &name)
        .await
        .map_err(db_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn enable_extension(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(name): Path<String>,
    Json(body): Json<Named>,
) -> ApiResult<StatusCode> {
    let _apt = if !postgres::missing_extension_packages(
        app.platform.as_ref(),
        std::slice::from_ref(&body.name),
    )
    .map_err(anyhow::Error::from)?
    .is_empty()
    {
        Some(app.gate.apt().await?)
    } else {
        None
    };
    postgres::enable_extension(&app.db, app.platform.as_ref(), &name, &body.name)
        .await
        .map_err(db_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn redis_list(
    Extract(app): Extract<AppState>,
    _: Caller,
) -> ApiResult<Json<Vec<redis::Listed>>> {
    Ok(Json(redis::list(&app.db).await?))
}

async fn database(app: &AppState, name: &str) -> ApiResult<Database> {
    postgres::by_name(&app.db, name)
        .await?
        .ok_or_else(|| ApiError::not_found(DbError::NotFound.to_string()))
}

/// A role's URL or label changed: every app linked to the database gets its env file again.
pub(crate) async fn rewrite_linked(app: &AppState, name: &str) -> ApiResult<()> {
    let db = database(app, name).await?;
    for slug in &db.linked_apps {
        if let Some(linked) = apps::by_slug(&app.db, slug).await? {
            provision::write_env(&app.db, app.platform.as_ref(), &linked).await?;
        }
    }
    Ok(())
}

async fn list_roles(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(name): Path<String>,
) -> ApiResult<Json<Vec<Role>>> {
    let db = database(&app, &name).await?;
    Ok(Json(db.roles))
}

async fn create_role(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path(name): Path<String>,
    Json(body): Json<NewRole>,
) -> ApiResult<(StatusCode, Json<Role>)> {
    let db = database(&app, &name).await?;
    let role = postgres::roles::create(&app.db, app.platform.as_ref(), &db, body)
        .await
        .map_err(db_error)?;
    rewrite_linked(&app, &name).await?;
    Ok((StatusCode::CREATED, Json(role)))
}

async fn remove_role(
    Extract(app): Extract<AppState>,
    caller: Caller,
    Path((name, role)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    caller.person()?;
    let db = database(&app, &name).await?;
    postgres::roles::remove(&app.db, app.platform.as_ref(), &db, &role)
        .await
        .map_err(db_error)?;
    rewrite_linked(&app, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn rotate_role(
    Extract(app): Extract<AppState>,
    _: Caller,
    Path((name, role)): Path<(String, String)>,
) -> ApiResult<Json<Role>> {
    let db = database(&app, &name).await?;
    let rotated = postgres::roles::rotate(&app.db, app.platform.as_ref(), &db, &role)
        .await
        .map_err(db_error)?;
    rewrite_linked(&app, &name).await?;
    Ok(Json(rotated))
}

#[derive(Serialize)]
struct RoleUrl {
    url: String,
}

async fn role_url(
    Extract(app): Extract<AppState>,
    caller: Caller,
    Path((name, role)): Path<(String, String)>,
) -> ApiResult<Json<RoleUrl>> {
    if caller.user().is_none() {
        return Err(ApiError::new(StatusCode::FORBIDDEN, PEOPLE_ONLY));
    }
    let db = database(&app, &name).await?;
    let url = postgres::roles::url(&app.db, &db, &role)
        .await
        .map_err(db_error)?;
    Ok(Json(RoleUrl { url }))
}

pub fn db_error(e: anyhow::Error) -> ApiError {
    match e.downcast_ref::<DbError>() {
        Some(DbError::Taken(_)) | Some(DbError::Linked(..)) | Some(DbError::Conflict(_)) => {
            ApiError::conflict(e.to_string())
        }
        Some(DbError::NotFound) | Some(DbError::Missing(_)) => ApiError::not_found(e.to_string()),
        Some(DbError::Invalid(_)) | Some(DbError::Host(_)) => ApiError::bad_request(e.to_string()),
        None => e.into(),
    }
}
