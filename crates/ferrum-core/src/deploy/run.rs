use super::log::Log;
use super::steps::Job;
use super::{Outcome, by_id};
use crate::apps;
use crate::github::Api;
use crate::release::Gate;
use crate::runtime::Mirrors;
use crate::runtime::toolchain::Store;
use crate::settings;
use crate::state::State;
use anyhow::Context;
use ferrum_platform::Platform;
use std::sync::Arc;
use std::time::Duration;

pub const DISK_MIN_BYTES: u64 = 1024 * 1024 * 1024;
pub const CPU_WEIGHT: u32 = 50;
pub const IO_WEIGHT: u32 = 50;

#[derive(Clone)]
pub struct Ctx {
    pub state: State,
    pub platform: Arc<dyn Platform>,
    pub github: Api,
    pub http: reqwest::Client,
    pub probe: reqwest::Client,
    pub log: Log,
    pub toolchains: Store,
    pub mirrors: Mirrors,
    pub gate: Gate,
    pub build_memory_mb: u64,
    pub build_timeout: Duration,
    pub migrate_timeout: Duration,
    pub health_interval: Duration,
    /// How long a process without a port must stay up after starting to count as healthy.
    pub settle: Duration,
}

impl Ctx {
    pub fn new(
        state: State,
        platform: Arc<dyn Platform>,
        github: Api,
        http: reqwest::Client,
        toolchains: Store,
        gate: Gate,
    ) -> Self {
        let total_kb = platform.total_memory_kb().unwrap_or(0);
        Self {
            state,
            platform,
            github,
            http,
            probe: crate::http::probe_client(),
            log: Log::default(),
            toolchains,
            mirrors: Mirrors::default(),
            gate,
            build_memory_mb: settings::default_memory_mb(total_kb),
            build_timeout: Duration::from_secs(settings::DEFAULT_BUILD_SECS),
            migrate_timeout: Duration::from_secs(settings::DEFAULT_MIGRATE_SECS),
            health_interval: Duration::from_secs(1),
            settle: Duration::from_secs(10),
        }
    }

    /// The limits are settings, read at the start of every run so a change applies next time.
    pub(crate) async fn with_current_limits(&self) -> anyhow::Result<Self> {
        let limits = settings::build_limits(&self.state, self.platform.as_ref()).await?;
        Ok(Self {
            build_memory_mb: limits.memory_mb,
            build_timeout: Duration::from_secs(limits.build_secs),
            migrate_timeout: Duration::from_secs(limits.migrate_secs),
            ..self.clone()
        })
    }
}

pub async fn run(ctx: &Ctx, deploy_id: &str) -> anyhow::Result<Outcome> {
    let deploy = by_id(&ctx.state, deploy_id)
        .await?
        .context("no such deploy")?;
    let app = apps::by_id(&ctx.state, &deploy.app_id)
        .await?
        .context("the application was deleted")?;
    let mut job = Job::new(ctx.with_current_limits().await?, app, deploy);
    let outcome = match job.pipeline().await {
        Ok(outcome) => outcome,
        Err(e) => job.abort(e).await?,
    };
    ctx.log.done(deploy_id, outcome);
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::processes::NewProcess;
    use crate::apps::tests::{new_app, state};
    use crate::apps::{self, App, NewApp, provision};
    use crate::deploy::tests::commit;
    use crate::deploy::{Commit, DeployState, StepStatus, Trigger, create, log, releases};
    use crate::postgres;
    use crate::runtime::RuntimeKind;
    use ferrum_platform::{Exit, FakePlatform};
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A real listener inside the allocator's range, answering one status on every path.
    struct Health {
        port: u16,
        hits: Arc<AtomicUsize>,
    }

    impl Health {
        async fn serve(status: u16) -> Self {
            let listener = loop {
                let port = 20000 + (rand::random::<u16>() % 9999);
                if let Ok(l) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                    break l;
                }
            };
            let port = listener.local_addr().unwrap().port();
            let hits = Arc::new(AtomicUsize::new(0));
            let counter = hits.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    counter.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                }
            });
            Self { port, hits }
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    fn ctx(state: &State, platform: &Arc<FakePlatform>) -> Ctx {
        let mut ctx = Ctx::new(
            state.clone(),
            platform.clone(),
            Api::at("http://127.0.0.1:1").with_fixed_token("ghs_fixed"),
            crate::http::client(),
            Store::at("/var/lib/ferrum/runtimes"),
            crate::release::noble_gate(),
        );
        ctx.health_interval = Duration::from_millis(20);
        ctx.settle = Duration::from_millis(30);
        ctx
    }

    async fn provisioned(
        state: &State,
        platform: &FakePlatform,
        slug: &str,
        port: u16,
        tweak: impl FnOnce(&mut NewApp),
    ) -> App {
        let mut new = new_app(slug, &[("/", "main", false)]);
        new.startup_budget_secs = 5;
        tweak(&mut new);
        let app = apps::create(state, new).await.unwrap();
        sqlx::query("UPDATE app_ports SET port = ? WHERE app_id = ? AND name = 'web'")
            .bind(port as i64)
            .bind(&app.id)
            .execute(&state.pool)
            .await
            .unwrap();
        let app = apps::by_slug(state, slug).await.unwrap().unwrap();
        provision::provision(state, platform, &app).await.unwrap();
        app
    }

    fn position(calls: &[String], needle: impl Fn(&str) -> bool) -> usize {
        calls
            .iter()
            .position(|c| needle(c))
            .unwrap_or_else(|| panic!("no matching call in {calls:#?}"))
    }

    async fn deploy(ctx: &Ctx, app: &App, sha: &str) -> (Outcome, crate::deploy::Deploy) {
        let d = create(&ctx.state, app, Trigger::Manual, "main", &commit(sha))
            .await
            .unwrap();
        let outcome = run(ctx, &d.id).await.unwrap();
        (outcome, by_id(&ctx.state, &d.id).await.unwrap().unwrap())
    }

    #[tokio::test]
    async fn a_full_deploy_runs_every_state_in_order_and_ends_live() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.set_head("a3f9c2d4e81b06f5c9a2");
        p.script_run("bun install", &["+ 412 packages"], Exit::Code(0));
        p.script_run("bun run build", &["Compiled"], Exit::Code(0));
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |_| {}).await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "a3f9c2d4e81b06f5c9a2").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);

        let calls = p.calls();
        let clone = position(&calls, |c| {
            c.starts_with("git_clone https://github.com/irixsoft/ledger.git main /var/lib/ferrum/apps/ledger/releases/")
        });
        let checkout = position(&calls, |c| {
            c.starts_with("git_checkout") && c.ends_with(" auth a3f9c2d4e81b06f5c9a2")
        });
        assert!(
            calls[clone].ends_with(" auth"),
            "the token rides in git's environment, never in the URL: {}",
            calls[clone]
        );
        let env = calls
            .iter()
            .rposition(|c| c == "write_file /var/lib/ferrum/apps/ledger/env 600")
            .unwrap();
        let install = position(&calls, |c| {
            c.starts_with("run_scoped ferrum-build-ledger") && c.contains("bun install")
        });
        let build = position(&calls, |c| {
            c.starts_with("run_scoped") && c.contains("bun run build")
        });
        let swap = position(&calls, |c| {
            c.starts_with("symlink_swap /var/lib/ferrum/apps/ledger/releases/")
                && c.ends_with(" /var/lib/ferrum/apps/ledger/current")
        });
        let start = position(&calls, |c| c == "service enable-now ferrum-app-ledger-web");
        assert!(
            clone < checkout
                && checkout < env
                && env < install
                && install < build
                && build < swap
                && swap < start,
            "{calls:#?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.contains("postgres_dump") || c.contains("/apps/ledger/maintenance")),
            "no migration command, so no snapshot and no pause: {calls:#?}"
        );
        assert!(!calls.join("\n").contains("x-access-token"));
        assert!(health.hits() >= 1);

        assert_eq!(d.commit_sha.as_deref(), Some("a3f9c2d4e81b06f5c9a2"));
        let skipped: Vec<_> = d
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Skipped)
            .map(|s| s.state)
            .collect();
        assert_eq!(
            skipped,
            vec![
                DeployState::InstallingSystemPackages,
                DeployState::Snapshotting,
                DeployState::MaintenanceOn,
                DeployState::Migrating,
                DeployState::MaintenanceOff
            ]
        );
        assert!(
            d.steps
                .iter()
                .all(|s| s.status != StepStatus::Pending && s.status != StepStatus::Active)
        );
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        assert!(app.current_release_id.is_some());
        assert_eq!(app.current_release_id, d.release_id);
        let release = releases::by_id(&state, d.release_id.as_ref().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(release.current);
        assert!(release.dir.ends_with("_a3f9c2d"));
        assert_eq!(
            p.link("/var/lib/ferrum/apps/ledger/current").as_deref(),
            Some(release.dir.as_str())
        );

        let lines = log::lines(&state, &d.id, 0).await.unwrap();
        let text: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert!(text.contains(&"→ Building"), "{text:#?}");
        assert!(text.contains(&"Compiled"));
        assert!(text.contains(&"+ 412 packages"));
        assert!(text.iter().any(|l| l.starts_with("Live at a3f9c2d")));
    }

    #[tokio::test]
    async fn a_build_that_fails_on_a_missing_variable_names_it() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.script_run(
            "bun run build",
            &[
                "❌ Invalid environment variables: {",
                "  NEXT_PUBLIC_APP_URL: [ 'Required' ]",
                "}",
                "error: script \"build\" exited with code 1",
            ],
            Exit::Code(1),
        );
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |_| {}).await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Failed);
        assert_eq!(
            d.failure_reason.as_deref(),
            Some("The build failed: NEXT_PUBLIC_APP_URL is not set")
        );

        p.script_run(
            "bun run build",
            &["Error: SENTRY_DSN is not set"],
            Exit::Code(1),
        );
        let (_, d) = deploy(&ctx, &app, "abc1235").await;
        assert_eq!(
            d.failure_reason.as_deref(),
            Some("The build failed: SENTRY_DSN is not set")
        );
        let entries = apps::env::entries(&state, &app.id).await.unwrap();
        let sentry = entries.iter().find(|e| e.key == "SENTRY_DSN").unwrap();
        assert_eq!(sentry.source.as_deref(), Some("named by the failed build"));

        p.script_run(
            "bun run build",
            &["error TS2307: Cannot find module './x'"],
            Exit::Code(2),
        );
        let (_, d) = deploy(&ctx, &app, "abc1236").await;
        assert_eq!(
            d.failure_reason.as_deref(),
            Some("The build exited with status 2: error TS2307: Cannot find module './x'")
        );
    }

    #[tokio::test]
    async fn packages_in_the_file_install_before_the_build_and_a_dropped_one_is_kept() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.follow_repo_file = true;
            new.packages = vec!["ffmpeg".into()];
        })
        .await;
        p.serve_clone(&[
            ("ferrum.toml", "packages = [\"libvips42\"]\n"),
            ("Aptfile", "imagemagick\n"),
        ]);
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);

        let calls = p.calls();
        let install = calls
            .iter()
            .position(|c| c == "install_packages ffmpeg libvips42")
            .expect("the file's package is installed with the kept one");
        let build = calls
            .iter()
            .position(|c| c.starts_with("run_scoped") && c.contains("bun install"))
            .unwrap();
        assert!(install < build, "{calls:#?}");
        assert!(
            !calls.iter().any(|c| c.contains("imagemagick")),
            "the Aptfile is not read: {calls:#?}"
        );
        assert!(p.calls_matching("remove_packages").is_empty());
        let stored = crate::apps::by_slug(&state, "ledger")
            .await
            .unwrap()
            .unwrap()
            .packages;
        assert_eq!(stored, vec!["ffmpeg", "libvips42"]);
        let kept: Vec<_> = crate::events::list(&state, 10, true)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "package_dropped")
            .collect();
        assert_eq!(kept.len(), 1, "{kept:#?}");
        assert_eq!(kept[0].subject, "ffmpeg");
        assert_eq!(d.steps[2].note.as_deref(), Some("2 packages"));
    }

    #[tokio::test]
    async fn a_package_the_archive_does_not_know_stops_the_deploy_before_apt_runs() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.follow_repo_file = true;
        })
        .await;
        p.set_known_packages(&["ffmpeg"]);
        p.serve_clone(&[("ferrum.toml", "packages = [\"ffmpeg\", \"libvips42\"]\n")]);
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Failed);
        assert_eq!(d.steps[2].state, DeployState::InstallingSystemPackages);
        assert_eq!(d.steps[2].status, StepStatus::Failed);
        assert!(
            d.failure_reason
                .as_deref()
                .unwrap()
                .contains("No Ubuntu package is named `libvips42`."),
            "{:?}",
            d.failure_reason
        );
        assert!(
            !p.calls()
                .iter()
                .any(|c| c.starts_with("install_packages") && c != "install_packages git")
        );
    }

    #[tokio::test]
    async fn the_file_s_runtime_and_version_are_used_once_installed() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.2.3\"\n")]);
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.follow_repo_file = true;
        })
        .await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Failed);
        assert_eq!(
            d.failure_reason.as_deref(),
            Some(
                "ferrum.toml asks for Bun 1.2.3, which is not installed. Install it from System → Runtimes, then deploy again."
            )
        );

        sqlx::query("INSERT INTO toolchains (kind, version, path, size_bytes) VALUES ('bun', '1.2.3', '/x', 1)")
            .execute(&state.pool)
            .await
            .unwrap();
        let (outcome, d) = deploy(&ctx, &app, "abc1235").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        assert_eq!(app.runtime, RuntimeKind::Bun);
        assert_eq!(app.toolchain, RuntimeKind::Bun);
        assert_eq!(app.runtime_version, "1.2.3");
    }

    #[tokio::test]
    async fn a_required_database_url_is_met_by_the_linked_database() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[("ferrum.toml", "[env]\nrequired = [\"DATABASE_URL\"]\n")]);
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.follow_repo_file = true;
        })
        .await;
        postgres::create(&state, p.as_ref(), postgres::tests::new("ledger_prod"))
            .await
            .unwrap();
        postgres::link(&state, &app.id, "ledger_prod")
            .await
            .unwrap();
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);
    }

    #[tokio::test]
    async fn a_required_variable_without_a_value_refuses_the_deploy_before_the_build() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[(
            "ferrum.toml",
            "[env]\nrequired = [\"SESSION_SECRET\", \"SMTP_HOST\"]\n[env.UPLOADS_DIR]\ndefault = \"{{shared}}/uploads\"\n[env.SMTP_PORT]\ndefault = \"587\"\n[env.SMTP_USER]\nabout = \"Leave empty for a relay without a login\"\noptional = true\n",
        )]);
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.follow_repo_file = true;
        })
        .await;
        apps::env::set(&state, &app.id, "SMTP_HOST", "mail.example.com")
            .await
            .unwrap();
        let ctx = ctx(&state, &p);
        let before = p.calls().len();
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Failed);
        assert_eq!(
            d.failure_reason.as_deref(),
            Some(
                "SESSION_SECRET is required by ferrum.toml and has no value; set it on the Environment tab."
            )
        );
        let calls: Vec<String> = p.calls().into_iter().skip(before).collect();
        assert!(
            !calls.iter().any(|c| c.starts_with("run_scoped")
                || (c.starts_with("install_packages") && c != "install_packages git")),
            "nothing is built: {calls:#?}"
        );
        let refused = crate::events::list(&state, 10, true).await.unwrap();
        assert_eq!(refused[0].kind, "deploy_refused");
        assert!(
            apps::env::all(&state, &app.id).await.unwrap().len() == 1,
            "a refused deploy writes no default"
        );

        apps::env::set(&state, &app.id, "SESSION_SECRET", "s3cr3t")
            .await
            .unwrap();
        let (outcome, d) = deploy(&ctx, &app, "abc1235").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);
        let vars = apps::env::all(&state, &app.id).await.unwrap();
        assert!(
            vars.contains(&(
                "UPLOADS_DIR".to_string(),
                "/var/lib/ferrum/apps/ledger/shared/uploads".to_string()
            )),
            "{vars:?}"
        );
        let env = p.written("/var/lib/ferrum/apps/ledger/env").unwrap();
        assert!(env.contains("UPLOADS_DIR=/var/lib/ferrum/apps/ledger/shared/uploads\n"));
        assert!(env.contains("SMTP_PORT=587\n"), "{env}");
        assert!(
            !env.contains("SMTP_USER"),
            "an optional key left empty is not written and holds nothing back"
        );
        let entries = apps::env::entries(&state, &app.id).await.unwrap();
        let user = entries.iter().find(|e| e.key == "SMTP_USER").unwrap();
        assert!(user.optional && !user.set);
        let text: Vec<String> = log::lines(&state, &d.id, 0)
            .await
            .unwrap()
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert!(
            text.iter()
                .any(|t| t.ends_with("; 4 variables required, 1 optional")),
            "{text:#?}"
        );
    }

    #[tokio::test]
    async fn a_bun_app_gets_node_beside_bun_before_its_first_command() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.runtime = RuntimeKind::Bun;
            new.toolchain = RuntimeKind::Bun;
            new.runtime_version = "1.2.3".into();
        })
        .await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);

        let calls = p.calls();
        let link = position(&calls, |c| {
            c == "symlink_swap bun /var/lib/ferrum/runtimes/bun/1.2.3/node"
        });
        let bunx = position(&calls, |c| {
            c == "symlink_swap bun /var/lib/ferrum/runtimes/bun/1.2.3/bunx"
        });
        let install = position(&calls, |c| {
            c.starts_with("run_scoped") && c.contains("bun install")
        });
        assert!(link < install && bunx < install, "{calls:#?}");
    }

    #[tokio::test]
    async fn the_build_runs_as_the_app_user_with_the_env_file_the_toolchain_and_the_cache() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |_| {}).await;
        apps::env::set(&state, &app.id, "SECRET", "hunter2")
            .await
            .unwrap();
        postgres::create(&state, p.as_ref(), postgres::tests::new("ledger_prod"))
            .await
            .unwrap();
        postgres::link(&state, &app.id, "ledger_prod")
            .await
            .unwrap();
        sqlx::query("INSERT INTO toolchains (kind, version, path, size_bytes) VALUES ('bun', '1.2.3', '/x', 1)")
            .execute(&state.pool)
            .await
            .unwrap();
        let ctx = ctx(&state, &p);
        let (outcome, _) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live);

        let runs = p.runs();
        assert_eq!(runs.len(), 2);
        let build = &runs[1];
        assert_eq!(build.user, "ferrum-ledger");
        assert!(
            build
                .cwd
                .starts_with("/var/lib/ferrum/apps/ledger/releases/")
        );
        assert_eq!(
            build.memory_max_mb, 1536,
            "the fake's 2 GiB less the reserve"
        );
        assert_eq!(build.timeout, Duration::from_secs(1200));
        assert_eq!(build.cpu_weight, 50);
        assert_eq!(build.unit.len(), "ferrum-build-ledger-".len() + 7);
        let get = |k: &str| {
            build
                .env
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(
            get("PATH").unwrap(),
            "/var/lib/ferrum/runtimes/node/22.11.0/bin:/var/lib/ferrum/runtimes/bun/1.2.3:/usr/local/bin:/usr/bin:/bin",
            "bun commands on a node app find bun, and node is still node"
        );
        assert_eq!(
            get("npm_config_cache").as_deref(),
            Some("/var/lib/ferrum/apps/ledger/shared/cache/npm")
        );
        assert_eq!(
            get("BUN_INSTALL_CACHE_DIR").as_deref(),
            Some("/var/lib/ferrum/apps/ledger/shared/cache/bun")
        );
        assert_eq!(
            get("HOME").as_deref(),
            Some("/var/lib/ferrum/apps/ledger/shared")
        );
        assert_eq!(get("SECRET").as_deref(), Some("hunter2"));
        assert!(
            get("DATABASE_URL")
                .unwrap()
                .starts_with("postgres://ledger_prod:")
        );
        assert_eq!(
            get("PORT").as_deref(),
            Some(health.port.to_string().as_str())
        );
        assert_eq!(
            get("NODE_ENV"),
            None,
            "production at install time drops devDependencies"
        );
        assert_eq!(build.env.iter().filter(|(k, _)| k == "PATH").count(), 1);

        let calls = p.calls();
        let link = position(&calls, |c| {
            c.starts_with("symlink_as ferrum-ledger /var/lib/ferrum/apps/ledger/shared/cache/next ")
                && c.ends_with("/.next/cache")
        });
        let build = position(&calls, |c| {
            c.starts_with("run_scoped") && c.contains("bun run build")
        });
        let made = position(&calls, |c| {
            c.starts_with("make_dirs /var/lib/ferrum/apps/ledger/releases/") && c.ends_with(" 750")
        });
        let clone = position(&calls, |c| c.starts_with("git_clone"));
        let secured = position(&calls, |c| {
            c.starts_with("secure_release /var/lib/ferrum/apps/ledger/releases/")
                && c.ends_with(" ferrum-ledger")
        });
        assert!(
            made < clone && clone < secured && secured < link && link < build,
            "{calls:#?}"
        );
        assert!(
            calls.contains(
                &"make_dirs_as ferrum-ledger /var/lib/ferrum/apps/ledger/shared/cache/next 750"
                    .to_string()
            )
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("chown_tree /var/lib/ferrum/apps/ledger/shared")),
            "root never walks a tree the app controls"
        );
    }

    async fn migrating_app(state: &State, p: &FakePlatform, port: u16, pause: bool) -> App {
        let app = provisioned(state, p, "ledger", port, |new| {
            new.commands.migrate = Some("bun run db:migrate".into());
            new.pause_for_migrations = pause;
        })
        .await;
        postgres::create(state, p, postgres::tests::new("ledger_prod"))
            .await
            .unwrap();
        postgres::link(state, &app.id, "ledger_prod").await.unwrap();
        app
    }

    #[tokio::test]
    async fn a_migration_command_snapshots_pauses_migrates_and_lifts_after_health() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(200).await;
        let app = migrating_app(&state, &p, health.port, true).await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);

        let calls = p.calls();
        let build = position(&calls, |c| {
            c.starts_with("run_scoped") && c.contains("bun run build")
        });
        let dump = position(&calls, |c| {
            c.starts_with("postgres_dump ledger_prod /var/lib/ferrum/snapshots/ledger_prod/")
        });
        let pause = position(&calls, |c| {
            c == "write_file /var/lib/ferrum/apps/ledger/maintenance 644"
        });
        let migrate = position(&calls, |c| {
            c.starts_with("run_scoped") && c.contains("db:migrate")
        });
        let swap = position(&calls, |c| {
            c.starts_with("symlink_swap /var/lib/ferrum/apps/ledger/releases/")
        });
        let start = position(&calls, |c| c == "service enable-now ferrum-app-ledger-web");
        let lift = position(&calls, |c| {
            c == "remove_file /var/lib/ferrum/apps/ledger/maintenance"
        });
        assert!(
            build < dump
                && dump < pause
                && pause < migrate
                && migrate < swap
                && swap < start
                && start < lift,
            "{calls:#?}"
        );
        assert!(
            calls.contains(&"write_file /var/lib/ferrum/pages/maintenance.html 644".to_string())
        );

        let migration = p
            .runs()
            .into_iter()
            .find(|r| r.command == "bun run db:migrate")
            .unwrap();
        assert!(
            migration
                .cwd
                .starts_with("/var/lib/ferrum/apps/ledger/releases/")
        );
        assert!(
            migration
                .env
                .iter()
                .any(|(k, v)| k == "DATABASE_URL" && v.contains("ledger_prod"))
        );
        assert!(
            migration
                .env
                .iter()
                .any(|(k, v)| k == "NODE_ENV" && v == "production")
        );
        assert_eq!(d.snapshots.len(), 1);
        assert_eq!(d.snapshots[0].database, "ledger_prod");
        let skipped: Vec<_> = d
            .steps
            .iter()
            .filter(|s| s.status != StepStatus::Done)
            .map(|s| s.state)
            .collect();
        assert_eq!(
            skipped,
            vec![DeployState::InstallingSystemPackages],
            "{:#?}",
            d.steps
        );
        assert_eq!(d.steps[5].note.as_deref(), Some("1 database(s)"));
    }

    #[tokio::test]
    async fn pause_for_migrations_off_keeps_serving() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(200).await;
        let app = migrating_app(&state, &p, health.port, false).await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live);
        let calls = p.calls();
        assert!(
            !calls.iter().any(|c| c.contains("/apps/ledger/maintenance")),
            "{calls:#?}"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.starts_with("postgres_dump ledger_prod"))
        );
        assert_eq!(d.steps[6].status, StepStatus::Skipped);
        assert_eq!(d.steps[6].note.as_deref(), Some("traffic kept flowing"));
        assert_eq!(d.steps[11].status, StepStatus::Skipped);
    }

    #[tokio::test]
    async fn a_failed_migration_aborts_before_the_swap_and_keeps_the_old_release() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(200).await;
        let app = migrating_app(&state, &p, health.port, true).await;
        let ctx = ctx(&state, &p);
        let (first, _) = deploy(&ctx, &app, "1111111").await;
        assert_eq!(first, Outcome::Live);
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        let old = app.current_release_id.clone().unwrap();

        p.script_run(
            "db:migrate",
            &["applying 0002", "ERROR: relation \"users\" already exists"],
            Exit::Code(1),
        );
        let before = p.calls().len();
        let (outcome, d) = deploy(&ctx, &app, "2222222").await;
        assert_eq!(outcome, Outcome::Failed);
        let reason = d.failure_reason.unwrap();
        assert!(reason.contains("status 1"), "{reason}");
        assert!(reason.contains("already exists"), "{reason}");
        let calls: Vec<String> = p.calls().into_iter().skip(before).collect();
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("symlink_swap") && c.ends_with("/current")),
            "{calls:#?}"
        );
        assert!(calls.contains(&"remove_file /var/lib/ferrum/apps/ledger/maintenance".to_string()));
        assert!(
            calls
                .iter()
                .any(|c| c.starts_with("remove_tree /var/lib/ferrum/apps/ledger/releases/")),
            "the half-built release is removed"
        );
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        assert_eq!(app.current_release_id.as_deref(), Some(old.as_str()));
        assert_eq!(
            d.snapshots.len(),
            1,
            "the snapshot survives for the restore button"
        );
        assert_eq!(d.steps[7].status, StepStatus::Failed);
        assert_eq!(d.release_id, None);
    }

    #[tokio::test]
    async fn a_build_killed_by_its_memory_limit_names_the_limit() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.script_run(
            "bun run build",
            &["FATAL ERROR: heap out of memory"],
            Exit::Killed { signal: 9 },
        );
        let app = provisioned(&state, &p, "ledger", 20999, |_| {}).await;
        let before = p.calls().len();
        let ctx = ctx(&state, &p);
        settings::set_build_limits(
            &state,
            p.as_ref(),
            settings::BuildLimits {
                memory_mb: 1200,
                build_secs: 300,
                migrate_secs: 120,
            },
        )
        .await
        .unwrap();
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Failed);
        assert_eq!(
            d.failure_reason.as_deref(),
            Some(
                "The build exceeded 1200 MB and was stopped. Raise the build limit or reduce peak memory."
            )
        );
        let build = p.runs().last().unwrap().clone();
        assert_eq!(build.memory_max_mb, 1200, "the setting reaches the scope");
        assert_eq!(build.timeout, Duration::from_secs(300));
        assert!(releases::for_app(&state, &app.id).await.unwrap().is_empty());
        assert!(
            p.calls()
                .iter()
                .any(|c| c.starts_with("remove_tree /var/lib/ferrum/apps/ledger/releases/"))
        );
        assert_eq!(
            p.list_dir(Path::new("/var/lib/ferrum/apps/ledger/releases"))
                .unwrap(),
            Vec::<String>::new()
        );
        assert!(!p.calls()[before..].iter().any(|c| c.starts_with("service")));

        p.script_run("bun run build", &[], Exit::TimedOut);
        let (_, d) = deploy(&ctx, &app, "abc1235").await;
        assert_eq!(
            d.failure_reason.as_deref(),
            Some("The build did not finish within 5 minutes.")
        );
        p.script_run("bun run build", &[], Exit::Code(137));
        let (_, d) = deploy(&ctx, &app, "abc1236").await;
        assert!(d.failure_reason.unwrap().starts_with("The build exceeded"));
    }

    #[tokio::test]
    async fn a_tag_that_changes_the_runtime_and_fails_health_rolls_back_onto_the_old_runtime() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[("ferrum.toml", "build = \"bun run build\"\n")]);
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.follow_repo_file = true;
        })
        .await;
        let ctx = ctx(&state, &p);
        let (first, _) = deploy(&ctx, &app, "1111111").await;
        assert_eq!(first, Outcome::Live);
        let before = apps::by_slug(&state, "ledger").await.unwrap().unwrap();

        sqlx::query("INSERT INTO toolchains (kind, version, path, size_bytes) VALUES ('bun', '1.2.3', '/x', 1)")
            .execute(&state.pool)
            .await
            .unwrap();
        p.serve_clone(&[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.2.3\"\n")]);
        let broken = Health::serve(500).await;
        sqlx::query("UPDATE app_ports SET port = ? WHERE app_id = ?")
            .bind(broken.port as i64)
            .bind(&app.id)
            .execute(&state.pool)
            .await
            .unwrap();
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        let (outcome, d) = deploy(&ctx, &app, "2222222").await;
        assert_eq!(outcome, Outcome::RolledBack, "{:?}", d.failure_reason);

        let after = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        assert_eq!(after.runtime, before.runtime);
        assert_eq!(after.toolchain, before.toolchain);
        assert_eq!(after.runtime_version, before.runtime_version);
        let unit = p
            .written("/etc/systemd/system/ferrum-app-ledger-web.service")
            .unwrap();
        assert!(
            unit.contains(&format!("runtimes/node/{}/bin", before.runtime_version)),
            "{unit}"
        );
    }

    #[tokio::test]
    async fn failed_health_rolls_back_to_the_previous_release_and_restarts_again() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |_| {}).await;
        let ctx = ctx(&state, &p);
        let (first, d1) = deploy(&ctx, &app, "1111111").await;
        assert_eq!(first, Outcome::Live);
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();

        let broken = Health::serve(500).await;
        sqlx::query("UPDATE app_ports SET port = ? WHERE app_id = ?")
            .bind(broken.port as i64)
            .bind(&app.id)
            .execute(&state.pool)
            .await
            .unwrap();
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        let before = p.calls().len();
        let (outcome, d2) = deploy(&ctx, &app, "2222222").await;
        assert_eq!(outcome, Outcome::RolledBack);
        let reason = d2.failure_reason.unwrap();
        assert!(reason.contains("did not pass within 5s"), "{reason}");
        assert!(reason.contains("Rolled back to 1111111"), "{reason}");
        assert!(broken.hits() >= 2);

        let calls: Vec<String> = p.calls().into_iter().skip(before).collect();
        let swaps: Vec<&String> = calls
            .iter()
            .filter(|c| c.starts_with("symlink_swap") && c.ends_with("/current"))
            .collect();
        assert_eq!(swaps.len(), 2, "{calls:#?}");
        let first_release = releases::by_id(&state, d1.release_id.as_ref().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(swaps[1].starts_with(&format!("symlink_swap {} ", first_release.dir)));
        assert_eq!(
            calls
                .iter()
                .filter(|c| *c == "service restart ferrum-app-ledger-web")
                .count(),
            2
        );
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        assert_eq!(app.current_release_id, d1.release_id);
        assert_eq!(d2.steps[10].status, StepStatus::Failed);
        assert!(d2.release_id.is_some(), "the built release stays on disk");
        assert_eq!(releases::for_app(&state, &app.id).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_first_deploy_whose_health_fails_stops_the_unit() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let broken = Health::serve(503).await;
        let app = provisioned(&state, &p, "ledger", broken.port, |_| {}).await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "1111111").await;
        assert_eq!(outcome, Outcome::Failed);
        assert!(d.failure_reason.unwrap().contains("did not pass within 5s"));
        assert!(
            p.calls()
                .contains(&"service stop ferrum-app-ledger-web".to_string())
        );
        assert_eq!(
            apps::by_slug(&state, "ledger")
                .await
                .unwrap()
                .unwrap()
                .current_release_id,
            None
        );
    }

    #[tokio::test]
    async fn a_static_site_ends_at_swapping() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let app = provisioned(&state, &p, "docs", 20998, |new| {
            new.processes = vec![NewProcess::folder("web", "dist")];
        })
        .await;
        let before = p.calls().len();
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);
        assert!(!p.calls()[before..].iter().any(|c| c.starts_with("service")));
        assert_eq!(d.steps[9].status, StepStatus::Skipped);
        assert_eq!(d.steps[10].status, StepStatus::Skipped);
        assert!(p.link("/var/lib/ferrum/apps/docs/current").is_some());
    }

    #[tokio::test]
    async fn a_manifest_with_two_processes_writes_two_units_and_checks_each() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[(
            "ferrum.toml",
            "[processes.web]\nstart = \"bun run serve\"\nhealth = \"/up\"\n[processes.jobs]\nstart = \"bun run jobs\"\n",
        )]);
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.follow_repo_file = true;
        })
        .await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);

        let web = p
            .written("/etc/systemd/system/ferrum-app-ledger-web.service")
            .unwrap();
        assert!(
            web.contains("ExecStart=/bin/sh -c 'bun run serve'"),
            "{web}"
        );
        let jobs = p
            .written("/etc/systemd/system/ferrum-app-ledger-jobs.service")
            .unwrap();
        assert!(
            jobs.contains("ExecStart=/bin/sh -c 'bun run jobs'"),
            "{jobs}"
        );
        assert!(!jobs.contains("PORT="));
        let calls = p.calls();
        assert!(calls.contains(&"service enable-now ferrum-app-ledger-web".to_string()));
        assert!(calls.contains(&"service enable-now ferrum-app-ledger-jobs".to_string()));
        let text: Vec<String> = log::lines(&state, &d.id, 0)
            .await
            .unwrap()
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert!(
            text.iter().any(|l| l.starts_with("ferrum.toml: processes")),
            "{text:#?}"
        );
        assert!(
            text.iter()
                .any(|l| l == "web healthy after 0s (/up answered 200)"),
            "{text:#?}"
        );
        assert!(
            text.iter()
                .any(|l| l.starts_with("jobs still running after")),
            "{text:#?}"
        );
        let stored = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        assert_eq!(stored.processes.len(), 2);
        assert_eq!(
            stored.process("web").unwrap().health_path.as_deref(),
            Some("/up")
        );
        assert_eq!(
            stored.port_of("web"),
            Some(health.port),
            "the web port survives the manifest"
        );
    }

    async fn following_migrating_app(state: &State, p: &FakePlatform, port: u16) -> App {
        let app = provisioned(state, p, "ledger", port, |new| {
            new.follow_repo_file = true;
            new.commands.migrate = Some("bun run db:migrate".into());
            new.pause_for_migrations = true;
        })
        .await;
        postgres::create(state, p, postgres::tests::new("ledger_prod"))
            .await
            .unwrap();
        postgres::link(state, &app.id, "ledger_prod").await.unwrap();
        app
    }

    #[tokio::test]
    async fn the_pause_stops_the_processes_that_run_not_the_ones_the_tag_adds() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[(
            "ferrum.toml",
            "[processes.web]\nstart = \"bun run serve\"\nhealth = \"/up\"\n",
        )]);
        let health = Health::serve(200).await;
        let app = following_migrating_app(&state, &p, health.port).await;
        let ctx = ctx(&state, &p);
        let (first, _) = deploy(&ctx, &app, "1111111").await;
        assert_eq!(first, Outcome::Live);

        p.serve_clone(&[(
            "ferrum.toml",
            "[processes.web]\nstart = \"bun run serve\"\nhealth = \"/up\"\n[processes.jobs]\nstart = \"bun run jobs\"\n",
        )]);
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        let before = p.calls().len();
        let (outcome, d) = deploy(&ctx, &app, "2222222").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);
        let calls: Vec<String> = p.calls().into_iter().skip(before).collect();
        assert!(calls.contains(&"service stop ferrum-app-ledger-web".to_string()));
        assert!(
            !calls.contains(&"service stop ferrum-app-ledger-jobs".to_string()),
            "a unit that does not exist yet is not stopped: {calls:#?}"
        );
        assert!(calls.contains(&"service enable-now ferrum-app-ledger-jobs".to_string()));
    }

    #[tokio::test]
    async fn a_redirect_to_somewhere_unreachable_still_counts_as_healthy() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(302).await;
        let app = provisioned(&state, &p, "ledger", health.port, |_| {}).await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);
    }

    #[tokio::test]
    async fn a_tag_that_adds_a_process_and_fails_to_build_leaves_the_app_as_it_was() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let web = "[processes.web]\nstart = \"bun run serve\"\nhealth = \"/up\"\n";
        p.serve_clone(&[("ferrum.toml", web)]);
        let health = Health::serve(200).await;
        let app = following_migrating_app(&state, &p, health.port).await;
        let ctx = ctx(&state, &p);
        let (first, _) = deploy(&ctx, &app, "1111111").await;
        assert_eq!(first, Outcome::Live);

        p.serve_clone(&[(
            "ferrum.toml",
            "[processes.web]\nstart = \"bun run serve\"\nhealth = \"/up\"\n[processes.jobs]\nstart = \"bun run jobs\"\n",
        )]);
        p.script_run("bun run build", &["boom"], Exit::Code(1));
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        let (failed, _) = deploy(&ctx, &app, "2222222").await;
        assert_eq!(failed, Outcome::Failed);
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        let names: Vec<&str> = app.processes.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["web"]);

        p.serve_clone(&[("ferrum.toml", web)]);
        p.script_run("bun run build", &[], Exit::Code(0));
        let (outcome, d) = deploy(&ctx, &app, "3333333").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);
    }

    #[tokio::test]
    async fn a_stored_process_without_a_unit_does_not_block_the_pause() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[(
            "ferrum.toml",
            "[processes.web]\nstart = \"bun run serve\"\nhealth = \"/up\"\n[processes.jobs]\nstart = \"bun run jobs\"\n",
        )]);
        let health = Health::serve(200).await;
        let app = following_migrating_app(&state, &p, health.port).await;
        let ctx = ctx(&state, &p);
        let (first, _) = deploy(&ctx, &app, "1111111").await;
        assert_eq!(first, Outcome::Live);
        p.remove_file(Path::new(
            "/etc/systemd/system/ferrum-app-ledger-jobs.service",
        ))
        .unwrap();
        p.fail_next("service stop ferrum-app-ledger-jobs");

        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        let (outcome, d) = deploy(&ctx, &app, "2222222").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);
    }

    #[tokio::test]
    async fn a_stop_that_fails_halfway_restarts_what_was_stopped() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[(
            "ferrum.toml",
            "[processes.web]\nstart = \"bun run serve\"\nhealth = \"/up\"\n[processes.jobs]\nstart = \"bun run jobs\"\n",
        )]);
        let health = Health::serve(200).await;
        let app = following_migrating_app(&state, &p, health.port).await;
        let ctx = ctx(&state, &p);
        let (first, _) = deploy(&ctx, &app, "1111111").await;
        assert_eq!(first, Outcome::Live);

        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        p.fail_next("service stop ferrum-app-ledger-web");
        let before = p.calls().len();
        let (outcome, d) = deploy(&ctx, &app, "2222222").await;
        assert_eq!(outcome, Outcome::Failed);
        assert!(
            d.failure_reason
                .as_deref()
                .unwrap_or_default()
                .contains("stopping ferrum-app-ledger-web"),
            "{:?}",
            d.failure_reason
        );
        let calls: Vec<String> = p.calls().into_iter().skip(before).collect();
        assert!(calls.contains(&"service stop ferrum-app-ledger-jobs".to_string()));
        assert!(
            calls.contains(&"service start ferrum-app-ledger-jobs".to_string()),
            "the process that was stopped comes back: {calls:#?}"
        );
        assert!(
            !calls.contains(&"service start ferrum-app-ledger-web".to_string()),
            "the one that never stopped is left alone: {calls:#?}"
        );
    }

    #[tokio::test]
    async fn a_worker_that_dies_within_the_settle_time_fails_the_deploy() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[(
            "ferrum.toml",
            "[processes.web]\nstart = \"bun run start\"\n[processes.jobs]\nstart = \"bun run jobs\"\n",
        )]);
        p.set_dead("ferrum-app-ledger-jobs");
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.follow_repo_file = true;
        })
        .await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Failed);
        assert!(
            d.failure_reason
                .as_deref()
                .unwrap()
                .starts_with("The process jobs stopped within"),
            "{:?}",
            d.failure_reason
        );
        assert!(
            p.calls()
                .contains(&"service stop ferrum-app-ledger-web".to_string())
        );
    }

    #[tokio::test]
    async fn a_tag_that_drops_a_process_a_path_points_at_is_refused_before_anything_is_touched() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[(
            "ferrum.toml",
            "[processes.web]\nstart = \"bun run start\"\n",
        )]);
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.follow_repo_file = true;
            new.processes.push(NewProcess {
                name: "realtime".into(),
                start: Some("bun run rt".into()),
                ..NewProcess::default()
            });
            new.routes.push(crate::apps::NewRoute {
                path: "/live".into(),
                process: "realtime".into(),
                websocket: true,
            });
        })
        .await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Failed);
        assert_eq!(
            d.failure_reason.as_deref(),
            Some("The tag has no process named realtime, which the path /live points at.")
        );
        assert!(
            !p.calls()
                .iter()
                .any(|c| c.starts_with("symlink_swap") && c.ends_with("/current")),
            "nothing was switched"
        );
        let stored = apps::by_slug(&state, "ledger").await.unwrap().unwrap();
        assert_eq!(stored.processes.len(), 2, "the stored list is untouched");
        let events = crate::events::list(&state, 10, true).await.unwrap();
        assert_eq!(events[0].kind, "deploy_refused");
        assert_eq!(events[0].subject, "ledger");
    }

    #[tokio::test]
    async fn a_tag_that_drops_a_process_a_domain_serves_is_refused() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[(
            "ferrum.toml",
            "[processes.web]\nstart = \"bun run start\"\n",
        )]);
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.follow_repo_file = true;
            new.processes.push(NewProcess {
                name: "admin".into(),
                start: Some("bun run admin".into()),
                ..NewProcess::default()
            });
            new.domains.push(crate::apps::domains::NewDomain {
                target: "admin".into(),
                .."admin.example.com".into()
            });
        })
        .await;
        let (outcome, d) = deploy(&ctx(&state, &p), &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Failed);
        assert_eq!(
            d.failure_reason.as_deref(),
            Some("The tag has no process named admin, which admin.example.com points at.")
        );
    }

    #[tokio::test]
    async fn the_file_s_build_command_runs_in_the_deploy_that_brings_it() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[(
            "ferrum.toml",
            "build = \"bun run build:prod\"\n[processes.web]\nstart = \"bun run serve\"\n",
        )]);
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.follow_repo_file = true;
        })
        .await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);
        let calls = p.calls();
        assert!(
            calls
                .iter()
                .any(|c| c.starts_with("run_scoped") && c.contains("bun run build:prod")),
            "the tag's own build command runs, not the stored one: {calls:#?}"
        );
        let web = p
            .written("/etc/systemd/system/ferrum-app-ledger-web.service")
            .unwrap();
        assert!(web.contains("bun run serve"));
    }

    #[tokio::test]
    async fn an_app_that_does_not_follow_its_file_ignores_it() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.serve_clone(&[(
            "ferrum.toml",
            "[processes.web]\nstart = \"bun run other\"\n[processes.jobs]\nstart = \"bun run jobs\"\n",
        )]);
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |_| {}).await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live, "{:?}", d.failure_reason);
        assert!(
            p.written("/etc/systemd/system/ferrum-app-ledger-jobs.service")
                .is_none()
        );
        let web = p
            .written("/etc/systemd/system/ferrum-app-ledger-web.service")
            .unwrap();
        assert!(web.contains("bun run start"), "{web}");
    }

    #[tokio::test]
    async fn a_deploy_without_a_sha_asks_github_and_fails_cleanly_when_it_cannot() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let app = provisioned(&state, &p, "ledger", 20997, |_| {}).await;
        let ctx = ctx(&state, &p);
        let d = create(&state, &app, Trigger::Webhook, "v1.0", &Commit::default())
            .await
            .unwrap();
        assert_eq!(run(&ctx, &d.id).await.unwrap(), Outcome::Failed);
        let d = by_id(&state, &d.id).await.unwrap().unwrap();
        assert!(d.failure_reason.unwrap().contains("GitHub"));
        assert!(!p.calls().iter().any(|c| c.starts_with("git_clone")));
        assert_eq!(d.steps[1].status, StepStatus::Failed);
    }

    #[tokio::test]
    async fn releases_are_pruned_to_five_and_the_current_link_follows_the_newest() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |_| {}).await;
        let ctx = ctx(&state, &p);
        for i in 0..7 {
            let (outcome, _) = deploy(&ctx, &app, &format!("{i}{i}{i}{i}{i}{i}{i}")).await;
            assert_eq!(outcome, Outcome::Live);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let on_disk = p
            .list_dir(Path::new("/var/lib/ferrum/apps/ledger/releases"))
            .unwrap();
        assert_eq!(on_disk.len(), 5, "{on_disk:?}");
        assert!(
            on_disk
                .iter()
                .all(|d| !d.ends_with("_0000000") && !d.ends_with("_1111111"))
        );
        assert_eq!(releases::for_app(&state, &app.id).await.unwrap().len(), 5);
        assert_eq!(
            p.calls()
                .iter()
                .filter(|c| *c == "service restart ferrum-app-ledger-web")
                .count(),
            6
        );
    }

    #[tokio::test]
    async fn a_deploy_refuses_to_start_below_the_disk_threshold() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.set_disk_free(200 * 1024 * 1024);
        let app = provisioned(&state, &p, "ledger", 20996, |_| {}).await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Failed);
        let reason = d.failure_reason.unwrap();
        assert!(reason.contains("200 MB"), "{reason}");
        assert!(reason.contains("1024 MB"), "{reason}");
        assert!(!p.calls().iter().any(|c| c.starts_with("git_clone")));
    }

    #[tokio::test]
    async fn system_packages_are_installed_before_dependencies_and_git_when_missing() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(200).await;
        let app = provisioned(&state, &p, "ledger", health.port, |new| {
            new.packages = vec!["ffmpeg".into()];
        })
        .await;
        let ctx = ctx(&state, &p);
        let (outcome, d) = deploy(&ctx, &app, "abc1234").await;
        assert_eq!(outcome, Outcome::Live);
        let calls = p.calls();
        let git = position(&calls, |c| c == "install_packages git");
        let clone = position(&calls, |c| c.starts_with("git_clone"));
        let ffmpeg = position(&calls, |c| c == "install_packages ffmpeg");
        let install = position(&calls, |c| {
            c.starts_with("run_scoped") && c.contains("bun install")
        });
        assert!(
            git < clone && clone < ffmpeg && ffmpeg < install,
            "{calls:#?}"
        );
        assert_eq!(d.steps[2].status, StepStatus::Done);
        assert_eq!(d.steps[2].note.as_deref(), Some("1 package"));

        p.write_file(Path::new("/usr/bin/git"), "", 0o755).unwrap();
        let before = p.calls().len();
        deploy(&ctx, &app, "abc1235").await;
        assert!(!p.calls()[before..].contains(&"install_packages git".to_string()));
    }

    #[tokio::test]
    async fn a_rollback_repoints_without_a_build_and_can_restore_the_snapshot() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        let health = Health::serve(200).await;
        let app = migrating_app(&state, &p, health.port, true).await;
        sqlx::query("INSERT INTO toolchains (kind, version, path, size_bytes) VALUES ('node', '22.11.0', '/x', 1)")
            .execute(&state.pool)
            .await
            .unwrap();
        let ctx = ctx(&state, &p);
        let (_, d1) = deploy(&ctx, &app, "1111111").await;
        let (_, d2) = deploy(&ctx, &app, "2222222").await;
        assert_eq!(d2.outcome, Some(Outcome::Live));
        let first = releases::by_id(&state, d1.release_id.as_ref().unwrap())
            .await
            .unwrap()
            .unwrap();
        let app = apps::by_slug(&state, "ledger").await.unwrap().unwrap();

        let before = p.calls().len();
        let rollback = create(
            &state,
            &app,
            Trigger::Rollback,
            &first.git_ref,
            &commit("1111111"),
        )
        .await
        .unwrap();
        crate::deploy::set_rollback_target(&state, &rollback.id, &first.id, Some(&d2.id))
            .await
            .unwrap();
        assert_eq!(run(&ctx, &rollback.id).await.unwrap(), Outcome::Live);
        let calls: Vec<String> = p.calls().into_iter().skip(before).collect();
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("run_scoped") || c.starts_with("git_clone")),
            "{calls:#?}"
        );
        let restore = position(&calls, |c| {
            c.starts_with("postgres_restore_as ledger_prod ledger_prod")
        });
        let pause = position(&calls, |c| {
            c == "write_file /var/lib/ferrum/apps/ledger/maintenance 644"
        });
        let swap = position(&calls, |c| {
            c == format!(
                "symlink_swap {} /var/lib/ferrum/apps/ledger/current",
                first.dir
            )
        });
        let stop = position(&calls, |c| c == "service stop ferrum-app-ledger-web");
        let restart = position(&calls, |c| c == "service enable-now ferrum-app-ledger-web");
        let lift = position(&calls, |c| {
            c == "remove_file /var/lib/ferrum/apps/ledger/maintenance"
        });
        assert!(
            pause < stop && stop < restore && restore < swap && swap < restart && restart < lift,
            "the process is down while the snapshot loads: {calls:#?}"
        );
        let d = by_id(&state, &rollback.id).await.unwrap().unwrap();
        assert_eq!(d.release_id.as_deref(), Some(first.id.as_str()));
        assert_eq!(d.steps[1].status, StepStatus::Skipped);
        assert_eq!(d.steps[1].note.as_deref(), Some("rolling back to 1111111"));
        assert_eq!(d.steps[7].note.as_deref(), Some("restored 1 snapshot(s)"));
        assert_eq!(
            apps::by_slug(&state, "ledger")
                .await
                .unwrap()
                .unwrap()
                .current_release_id,
            Some(first.id.clone())
        );
        assert_eq!(
            releases::for_app(&state, &app.id).await.unwrap().len(),
            2,
            "a rollback records no new release"
        );
    }
}
