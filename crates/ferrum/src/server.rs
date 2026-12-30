use crate::auth::webauthn::Challenges;
use axum::Router;
use axum::routing::get;
use ferrum_core::acme::Directory;
use ferrum_core::certs::Issuance;
use ferrum_core::deploy::{Ctx, Deployer};
use ferrum_core::dns::Lookup;
use ferrum_core::github::Api;
use ferrum_core::release::{Gate, HostRelease};
use ferrum_core::runtime::Mirrors;
use ferrum_core::runtime::toolchain::Store;
use ferrum_core::state::State;
use ferrum_core::update::{self, Updater};
use ferrum_platform::{Platform, Ubuntu};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use ed25519_dalek::VerifyingKey;
use tower_http::trace::TraceLayer;

use ferrum_core::{SOCKET_DIR, SOCKET_PATH};

/// Everything a test may want to stand a stub in for, exactly as `Directory::Custom` does for
/// Let's Encrypt.
#[derive(Clone)]
pub struct Deps {
    pub github: Api,
    pub platform: Arc<dyn Platform>,
    pub toolchains: Store,
    pub mirrors: Mirrors,
    pub gate: Gate,
    pub directory: Directory,
    pub lookup: Lookup,
    pub public_ip: Option<IpAddr>,
    /// The panel hostname, which is the `Host` nginx forwards to `/mcp`.
    pub hostname: Option<String>,
    /// Verifies release signatures; tests hand in the public half of a key they generated.
    pub update_key: VerifyingKey,
    pub binary: PathBuf,
}

impl Deps {
    pub fn for_host(platform: Arc<dyn Platform>, gate: Gate) -> Self {
        Self {
            update_key: update::verify::public_key(update::verify::PUBLIC_KEY_PEM)
                .expect("the compiled-in public key parses"),
            binary: PathBuf::from(ferrum_platform::ubuntu::FERRUM_BIN),
            github: Api::default(),
            platform,
            toolchains: Store::default(),
            mirrors: Mirrors::default(),
            gate,
            directory: Directory::LetsEncrypt,
            lookup: Lookup::Public,
            public_ip: None,
            hostname: None,
        }
    }
}

impl Default for Deps {
    fn default() -> Self {
        let platform: Arc<dyn Platform> = Arc::new(Ubuntu);
        let gate = Gate::new(HostRelease::detect(platform.as_ref()));
        Self::for_host(platform, gate)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Install {
    #[default]
    Idle,
    Running,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Job {
    Firewall,
    Fail2ban,
    Updates,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct JobStatus {
    pub running: bool,
    pub error: Option<String>,
}

impl From<Option<&Install>> for JobStatus {
    fn from(install: Option<&Install>) -> Self {
        match install {
            Some(Install::Running) => Self {
                running: true,
                error: None,
            },
            Some(Install::Failed(e)) => Self {
                running: false,
                error: Some(e.clone()),
            },
            _ => Self::default(),
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub db: State,
    pub challenges: Challenges,
    pub http: reqwest::Client,
    pub github: Api,
    pub platform: Arc<dyn Platform>,
    pub toolchains: Store,
    pub mirrors: Mirrors,
    pub gate: Gate,
    pub postgres_install: Arc<Mutex<Install>>,
    pub restores: Arc<Mutex<HashMap<String, Install>>>,
    pub hardening: Arc<Mutex<HashMap<Job, Install>>>,
    pub deployer: Deployer,
    pub certs: Issuance,
    pub hostname: Option<String>,
    pub updater: Updater,
}

impl AppState {
    pub fn new(db: State, deps: Deps) -> Self {
        let http = ferrum_core::http::client();
        let ctx = Ctx {
            mirrors: deps.mirrors.clone(),
            ..Ctx::new(
                db.clone(),
                deps.platform.clone(),
                deps.github.clone(),
                http.clone(),
                deps.toolchains.clone(),
                deps.gate.clone(),
            )
        };
        let updater = Updater::new(
            db.clone(),
            deps.platform.clone(),
            deps.github.clone(),
            http.clone(),
            update::Binary {
                path: deps.binary,
                unit: ferrum_core::FERRUM_UNIT.into(),
                version: crate::cli::VERSION.into(),
                target: update::target(),
                key: deps.update_key,
            },
        );
        Self {
            updater,
            db,
            challenges: Challenges::default(),
            http,
            github: deps.github,
            platform: deps.platform,
            toolchains: deps.toolchains,
            mirrors: deps.mirrors,
            gate: deps.gate,
            postgres_install: Arc::default(),
            restores: Arc::default(),
            hardening: Arc::default(),
            deployer: Deployer::start(ctx),
            certs: Issuance::new(deps.directory, deps.lookup, deps.public_ip),
            hostname: deps.hostname,
        }
    }

    /// Certificates take a minute and a request must not wait for one.
    pub fn issue_certificates_later(&self, app: ferrum_core::apps::App) {
        if app.domains.is_empty() {
            return;
        }
        let state = self.clone();
        tokio::spawn(async move {
            if let Err(e) = ferrum_core::certs::issue_for(
                &state.db,
                state.platform.as_ref(),
                &state.certs,
                &app,
            )
            .await
            {
                tracing::warn!(app = %app.slug, error = ?e, "certificate issuance failed");
            }
        });
    }
}

pub fn app(db: State) -> Router {
    router(AppState::new(db, Deps::default()))
}

pub fn app_with_github(db: State, github: Api) -> Router {
    app_with(
        db,
        Deps {
            github,
            ..Deps::default()
        },
    )
}

pub fn app_with(db: State, deps: Deps) -> Router {
    router(AppState::new(db, deps))
}

fn router(state: AppState) -> Router {
    let public = Router::new()
        .route("/api/health", get(crate::routes::health::get))
        .route("/api/version", get(crate::routes::version::get))
        .merge(crate::routes::auth::router())
        .merge(crate::routes::github::public_router())
        .merge(crate::routes::webhook::router());

    let protected = Router::new()
        .route("/api/me", get(crate::routes::me::get))
        .merge(crate::routes::users::router())
        .merge(crate::routes::sessions::router())
        .merge(crate::routes::tokens::router())
        .merge(crate::routes::github::router())
        .merge(crate::routes::apps::router())
        .merge(crate::routes::runtimes::router())
        .merge(crate::routes::databases::router())
        .merge(crate::routes::deploys::router())
        .merge(crate::routes::commands::router())
        .merge(crate::routes::host::router())
        .merge(crate::routes::logs::router())
        .merge(crate::routes::security::router())
        .merge(crate::routes::settings::router())
        .merge(crate::routes::nginx::router())
        .merge(crate::routes::update::router())
        .merge(crate::routes::notifications::router())
        .merge(crate::routes::dns_providers::router())
        .merge(crate::routes::help::router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::auth::require_caller,
        ));

    let mcp = Router::new()
        .fallback_service(crate::mcp::service(state.clone()))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::mcp::require_token,
        ));

    public
        .merge(protected)
        .nest_service("/mcp", mcp)
        .merge(crate::panel::router())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

pub async fn serve(data_dir: &Path) -> anyhow::Result<()> {
    let platform: Arc<dyn Platform> = Arc::new(Ubuntu);
    let release = HostRelease::detect(platform.as_ref());
    if release.known.is_none() {
        tracing::warn!(
            version = %release.version,
            codename = %release.codename,
            pretty_name = %release.pretty_name,
            "running on an unsupported Ubuntu release; installs and apt actions are paused"
        );
    }
    let gate = Gate::new(release);
    let mut state = State::open(data_dir).await?;
    ferrum_core::push::ensure_vapid(&state).await?;
    state.events_tx = Some(ferrum_core::push::spawn_fanout(
        state.clone(),
        ferrum_core::http::client(),
    ));
    let deps = Deps {
        directory: ferrum_core::acme::directory(&state).await?,
        hostname: ferrum_core::setup::hostname(&state).await?,
        ..Deps::for_host(platform, gate)
    };
    state.port_taken = {
        let platform = deps.platform.clone();
        Arc::new(move |port| platform.port_in_use(port))
    };
    if deps.hostname.is_some() {
        match ferrum_core::nginx::refresh_defaults(deps.platform.as_ref()) {
            Ok(true) => tracing::info!("nginx defaults refreshed"),
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, "refreshing the nginx defaults"),
        }
    }
    if let Some(hostname) = deps.hostname.clone() {
        match ferrum_core::nginx::refresh_panel_vhost(deps.platform.as_ref(), &hostname) {
            Ok(true) => tracing::info!("panel vhost refreshed"),
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, "refreshing the panel vhost"),
        }
    }
    match ferrum_core::apps::provision::secure_layouts(&state, deps.platform.as_ref()).await {
        Ok(failed) => {
            for (slug, e) in failed {
                tracing::warn!(app = %slug, error = %e, "securing the app's directory");
            }
        }
        Err(e) => tracing::warn!(error = %e, "securing the app directories"),
    }
    match ferrum_core::logs::secure_all(&state, deps.platform.as_ref()).await {
        Ok(failed) => {
            for (slug, e) in failed {
                tracing::warn!(app = %slug, error = %e, "securing the app's nginx logs");
            }
        }
        Err(e) => tracing::warn!(error = %e, "securing the app nginx logs"),
    }
    match ferrum_core::apps::provision::move_env_files(&state, deps.platform.as_ref()).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(apps = n, "app environment files moved out of shared/"),
        Err(e) => tracing::warn!(error = %e, "moving the app environment files"),
    }
    match ferrum_core::redis::refresh(&state, deps.platform.as_ref()).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(instances = n, "redis configuration refreshed"),
        Err(e) => tracing::warn!(error = %e, "refreshing the redis configuration"),
    }
    match ferrum_core::apps::provision::migrate_units(&state, deps.platform.as_ref()).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(apps = n, "app units moved to one per process"),
        Err(e) => tracing::warn!(error = %e, "moving app units to one per process"),
    }
    let start_guard = deps.gate.acquire_repair().await;
    let app_state = AppState::new(state.clone(), deps);
    {
        let state = state.clone();
        let platform = app_state.platform.clone();
        let gate = app_state.gate.clone();
        tokio::spawn(async move {
            if let Err(e) =
                ferrum_core::upgrade::start_with_guard(&state, platform.clone(), &gate, start_guard)
                    .await
            {
                tracing::warn!(error = %e, "running the Ubuntu upgrade repair");
            }
            if let Err(e) = ferrum_core::apps::fill_file_records(&state, platform.as_ref()).await {
                tracing::warn!(error = %e, "recording what each app's ferrum.toml states");
            }
            if let Err(e) = ferrum_core::security::bans::start(&state, platform.as_ref()).await {
                tracing::warn!(error = %e, "refreshing fail2ban at start");
            }
        });
    }
    {
        let state = state.clone();
        let github = app_state.github.clone();
        tokio::spawn(async move {
            if let Err(e) = github.follow_all(&state).await {
                tracing::warn!(error = %e, "following the apps' repositories");
            }
        });
    }
    ferrum_core::certs::spawn_sweeper(
        state.clone(),
        app_state.platform.clone(),
        app_state.certs.clone(),
    );
    ferrum_core::metrics::spawn_sampler(state, app_state.platform.clone());
    update::ticker::spawn(app_state.updater.clone());
    let platform = app_state.platform.clone();
    let socket = Path::new(SOCKET_PATH);
    platform.make_dirs(Path::new(SOCKET_DIR), 0o755)?;
    platform.remove_file(socket)?;
    let listener = tokio::net::UnixListener::bind(socket)?;
    platform.chmod(socket, 0o666)?;
    tracing::info!(socket = SOCKET_PATH, "listening");
    axum::serve(listener, router(app_state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    let term = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}
