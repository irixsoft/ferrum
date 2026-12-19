use crate::events::{self, Kind};
use crate::release::Gate;
use crate::runtime::RuntimeKind;
use crate::state::State;
use ferrum_platform::ubuntu::{
    NGINX_UNIT, REDIS_KEY_URL, SOURCES_DIR, UFW_CONF, is_empty_codename_line, nginx_repo_line,
    pg_cluster_unit, pgdg_repo_line, redis_repo_line,
};
use ferrum_platform::{AptSource, KnownRelease, Platform, ServiceAction};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::OwnedRwLockWriteGuard;

pub const RELEASE_KEY: &str = "host.release";
pub const REPAIR_KEY: &str = "host.repair";

const NGINX_REPO: &str = "nginx";
const PGDG_REPO: &str = "pgdg";
const REDIS_REPO: &str = "redis";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    NginxSource,
    PostgresSource,
    RedisSource,
    BrokenSourceLines,
    NginxUpgrade,
    PostgresUpgrade,
    RedisUpgrade,
    IcuForDotnet,
    Firewall,
}

impl Step {
    pub const ALL: &'static [Step] = &[
        Self::NginxSource,
        Self::PostgresSource,
        Self::RedisSource,
        Self::BrokenSourceLines,
        Self::NginxUpgrade,
        Self::PostgresUpgrade,
        Self::RedisUpgrade,
        Self::IcuForDotnet,
        Self::Firewall,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::NginxSource => "nginx source",
            Self::PostgresSource => "PostgreSQL source",
            Self::RedisSource => "Redis source",
            Self::BrokenSourceLines => "broken source lines",
            Self::NginxUpgrade => "nginx upgrade",
            Self::PostgresUpgrade => "PostgreSQL upgrade",
            Self::RedisUpgrade => "Redis upgrade",
            Self::IcuForDotnet => "ICU for .NET",
            Self::Firewall => "firewall",
        }
    }

    pub const fn source(self) -> Option<Step> {
        match self {
            Self::NginxUpgrade => Some(Self::NginxSource),
            Self::PostgresUpgrade => Some(Self::PostgresSource),
            Self::RedisUpgrade => Some(Self::RedisSource),
            Self::NginxSource
            | Self::PostgresSource
            | Self::RedisSource
            | Self::BrokenSourceLines
            | Self::IcuForDotnet
            | Self::Firewall => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Pending,
    Done,
    Failed { error: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repair {
    pub from: Option<String>,
    pub to: String,
    pub steps: Vec<(Step, StepState)>,
}

impl Repair {
    pub fn new(from: Option<String>, to: String) -> Self {
        Self {
            from,
            to,
            steps: Step::ALL.iter().map(|&s| (s, StepState::Pending)).collect(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub done: Vec<Step>,
    pub failed: Vec<(Step, String)>,
}

pub async fn current(state: &State) -> anyhow::Result<Option<Repair>> {
    let Some(raw) = state.get_setting(REPAIR_KEY).await? else {
        return Ok(None);
    };
    match serde_json::from_str(&raw) {
        Ok(repair) => Ok(Some(repair)),
        Err(e) => {
            tracing::warn!(error = %e, "ignoring malformed stored upgrade repair state");
            Ok(None)
        }
    }
}

pub async fn stored_release(state: &State) -> anyhow::Result<Option<String>> {
    state.get_setting(RELEASE_KEY).await
}

async fn save_repair(state: &State, repair: &Repair) -> anyhow::Result<()> {
    state
        .set_setting(REPAIR_KEY, &serde_json::to_string(repair)?)
        .await
}

fn has_empty_codename(source: &AptSource) -> bool {
    source.suite.is_none() || source.suite.as_deref().is_some_and(|s| s.starts_with('-'))
}

fn sources_need_repair(sources: &[AptSource]) -> bool {
    sources.iter().any(|s| !s.enabled || has_empty_codename(s))
}

fn is_sources_file(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("sources")
}

pub async fn plan(
    state: &State,
    platform: &dyn Platform,
    gate: &Gate,
) -> anyhow::Result<Option<Repair>> {
    let Some(release) = gate.release().known else {
        return Ok(None);
    };
    if let Some(repair) = current(state).await?
        && repair.to == release.codename
    {
        return Ok(Some(repair));
    }
    match stored_release(state).await? {
        None => {
            let sources = platform.apt_sources()?;
            state.set_setting(RELEASE_KEY, release.codename).await?;
            if sources_need_repair(&sources) {
                let repair = Repair::new(None, release.codename.to_string());
                save_repair(state, &repair).await?;
                Ok(Some(repair))
            } else {
                Ok(None)
            }
        }
        Some(stored) if stored != release.codename => {
            let repair = Repair::new(Some(stored), release.codename.to_string());
            save_repair(state, &repair).await?;
            Ok(Some(repair))
        }
        Some(_) => Ok(None),
    }
}

pub async fn refresh_redis_key(platform: Arc<dyn Platform>, gate: &Gate) {
    if gate.release().known.is_none() {
        return;
    }
    let result = tokio::task::spawn_blocking(move || {
        let has_redis = platform
            .apt_sources()?
            .into_iter()
            .any(|s| s.name == REDIS_REPO);
        if has_redis {
            platform.fetch_apt_key(REDIS_REPO, REDIS_KEY_URL)?;
        }
        Ok::<bool, ferrum_platform::PlatformError>(has_redis)
    })
    .await;
    match result {
        Ok(Ok(true)) => tracing::info!("refreshed Redis apt signing key"),
        Ok(Ok(false)) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, "refreshing the Redis apt signing key"),
        Err(e) => tracing::warn!(error = %e, "refreshing the Redis apt signing key"),
    }
}

pub async fn start(
    state: &State,
    platform: Arc<dyn Platform>,
    gate: &Gate,
) -> anyhow::Result<Outcome> {
    let guard = gate.acquire_repair().await;
    start_with_guard(state, platform, gate, guard).await
}

pub async fn start_with_guard(
    state: &State,
    platform: Arc<dyn Platform>,
    gate: &Gate,
    guard: OwnedRwLockWriteGuard<()>,
) -> anyhow::Result<Outcome> {
    refresh_redis_key(platform.clone(), gate).await;
    run_locked(state, platform, gate, guard).await
}

pub async fn run(
    state: &State,
    platform: Arc<dyn Platform>,
    gate: &Gate,
) -> anyhow::Result<Outcome> {
    let guard = gate.acquire_repair().await;
    run_locked(state, platform, gate, guard).await
}

async fn run_locked(
    state: &State,
    platform: Arc<dyn Platform>,
    gate: &Gate,
    _guard: OwnedRwLockWriteGuard<()>,
) -> anyhow::Result<Outcome> {
    let Some(release) = gate.release().known else {
        return Ok(Outcome::default());
    };
    let Some(mut repair) = plan(state, platform.as_ref(), gate).await? else {
        return Ok(Outcome::default());
    };
    let from = repair.from.clone();
    let to = repair.to.clone();
    let outcome = run_steps(
        &mut repair.steps,
        Step::BrokenSourceLines,
        Step::source,
        |s| step(state, platform.clone(), release, s),
        |steps| {
            let snapshot = Repair {
                from: from.clone(),
                to: to.clone(),
                steps: steps.to_vec(),
            };
            async move { save_repair(state, &snapshot).await }
        },
    )
    .await?;
    if repair
        .steps
        .iter()
        .all(|(_, state)| matches!(state, StepState::Done))
    {
        state.set_setting(RELEASE_KEY, &repair.to).await?;
        state.delete_setting(REPAIR_KEY).await?;
        let packages = {
            let platform = platform.clone();
            match tokio::task::spawn_blocking(move || installed_package_labels(platform.as_ref()))
                .await
            {
                Ok(Ok(packages)) => packages,
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "checking installed services for upgrade notification");
                    Vec::new()
                }
                Err(e) => {
                    tracing::warn!(error = %e, "checking installed services for upgrade notification");
                    Vec::new()
                }
            }
        };
        let sentence = finished_sentence(release.version, &packages);
        events::emit(
            state,
            Kind::UbuntuUpgrade,
            None,
            release.version,
            &sentence,
            Some("/system"),
        )
        .await;
    } else {
        for (failed_step, error) in &outcome.failed {
            let sentence = failed_sentence(release.version, *failed_step, error);
            events::emit(
                state,
                Kind::UbuntuUpgrade,
                None,
                release.version,
                &sentence,
                Some("/system"),
            )
            .await;
        }
    }
    Ok(Outcome {
        done: outcome.done,
        failed: outcome.failed,
    })
}

struct StepOutcome<S> {
    done: Vec<S>,
    failed: Vec<(S, String)>,
}

fn is_done<S: PartialEq>(steps: &[(S, StepState)], target: S) -> bool {
    steps
        .iter()
        .any(|(step, state)| *step == target && matches!(state, StepState::Done))
}

async fn run_steps<S, Exec, ExecFut, Save, SaveFut>(
    steps: &mut [(S, StepState)],
    broken_lines: S,
    source_of: fn(S) -> Option<S>,
    mut exec: Exec,
    mut save: Save,
) -> anyhow::Result<StepOutcome<S>>
where
    S: Copy + PartialEq,
    Exec: FnMut(S) -> ExecFut,
    ExecFut: Future<Output = anyhow::Result<()>>,
    Save: FnMut(&[(S, StepState)]) -> SaveFut,
    SaveFut: Future<Output = anyhow::Result<()>>,
{
    let mut outcome = StepOutcome {
        done: Vec::new(),
        failed: Vec::new(),
    };
    for i in 0..steps.len() {
        if matches!(steps[i].1, StepState::Done) {
            continue;
        }
        let current_step = steps[i].0;
        if let Some(source) = source_of(current_step)
            && (!is_done(steps, source) || !is_done(steps, broken_lines))
        {
            steps[i].1 = StepState::Pending;
            continue;
        }
        match exec(current_step).await {
            Ok(()) => {
                steps[i].1 = StepState::Done;
                outcome.done.push(current_step);
                if steps.iter().any(|(s, st)| {
                    source_of(*s) == Some(current_step) && !matches!(st, StepState::Done)
                }) && let Some((_, broken_state)) =
                    steps.iter_mut().find(|(s, _)| *s == broken_lines)
                    && matches!(broken_state, StepState::Done)
                {
                    *broken_state = StepState::Pending;
                }
            }
            Err(err) => {
                let message = format!("{err:#}");
                steps[i].1 = StepState::Failed {
                    error: message.clone(),
                };
                outcome.failed.push((current_step, message));
            }
        }
        save(steps).await?;
    }
    Ok(outcome)
}

pub fn finished_sentence(version: &str, packages: &[&str]) -> String {
    match packages {
        [] => format!("Ubuntu {version} upgrade finished."),
        [only] => {
            format!(
                "Ubuntu {version} upgrade finished: {only} now comes from its {version} source."
            )
        }
        [first, second] => format!(
            "Ubuntu {version} upgrade finished: {first} and {second} now come from their {version} sources."
        ),
        [head @ .., last] => format!(
            "Ubuntu {version} upgrade finished: {} and {last} now come from their {version} sources.",
            head.join(", ")
        ),
    }
}

pub fn failed_sentence(version: &str, step: Step, error: &str) -> String {
    let error = error.trim();
    let error = error.strip_suffix('.').unwrap_or(error);
    format!(
        "Ubuntu {version} upgrade: {} failed — {error}. Ferrum will try again at its next start.",
        step.name()
    )
}

pub async fn step(
    state: &State,
    platform: Arc<dyn Platform>,
    release: &'static KnownRelease,
    step: Step,
) -> anyhow::Result<()> {
    match step {
        Step::RedisUpgrade => upgrade_redis(state, platform).await,
        Step::IcuForDotnet => icu_for_dotnet(state, platform, release).await,
        other => {
            tokio::task::spawn_blocking(move || match other {
                Step::NginxSource => repair_source(
                    platform.as_ref(),
                    NGINX_REPO,
                    &nginx_repo_line(release.codename),
                ),
                Step::PostgresSource => repair_source(
                    platform.as_ref(),
                    PGDG_REPO,
                    &pgdg_repo_line(release.codename),
                ),
                Step::RedisSource => repair_source(
                    platform.as_ref(),
                    REDIS_REPO,
                    &redis_repo_line(release.codename),
                ),
                Step::BrokenSourceLines => broken_source_lines(platform.as_ref(), release),
                Step::NginxUpgrade => upgrade_nginx(platform.as_ref()),
                Step::PostgresUpgrade => upgrade_postgres(platform.as_ref()),
                Step::Firewall => check_firewall(platform.as_ref()),
                Step::RedisUpgrade | Step::IcuForDotnet => unreachable!(),
            })
            .await?
        }
    }
}

fn repair_source(platform: &dyn Platform, name: &str, line: &str) -> anyhow::Result<()> {
    let ours: Vec<AptSource> = platform
        .apt_sources()?
        .into_iter()
        .filter(|s| s.name == name)
        .collect();
    if ours.is_empty() {
        return Ok(());
    }
    if only_empty_codename_lists(platform, &ours) {
        return Ok(());
    }
    // Write the new `.list` before deleting `.sources` so a failed write leaves the source discoverable on retry.
    platform.write_apt_source(name, line)?;
    for source in &ours {
        if is_sources_file(&source.path) {
            platform.remove_file(&source.path)?;
        }
    }
    Ok(())
}

fn only_empty_codename_lists(platform: &dyn Platform, sources: &[AptSource]) -> bool {
    if sources.iter().any(|s| is_sources_file(&s.path)) {
        return false;
    }
    sources.iter().all(|s| {
        platform
            .read_file(&s.path)
            .ok()
            .flatten()
            .is_some_and(|text| {
                let mut saw_broken = false;
                for line in text.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    if is_empty_codename_line(line) {
                        saw_broken = true;
                    } else {
                        return false;
                    }
                }
                saw_broken
            })
    })
}

fn repo_line(name: &str, release: &'static KnownRelease) -> Option<String> {
    match name {
        NGINX_REPO => Some(nginx_repo_line(release.codename)),
        PGDG_REPO => Some(pgdg_repo_line(release.codename)),
        REDIS_REPO => Some(redis_repo_line(release.codename)),
        _ => None,
    }
}

fn has_source(platform: &dyn Platform, name: &str) -> anyhow::Result<bool> {
    Ok(platform
        .apt_sources()?
        .into_iter()
        .any(|s| s.name == name && s.enabled))
}

fn software_installed(platform: &dyn Platform, name: &str) -> anyhow::Result<bool> {
    match name {
        NGINX_REPO => Ok(!platform.installed_packages(&["nginx"])?.is_empty()),
        PGDG_REPO => Ok(platform.postgres_major_installed().is_some()),
        REDIS_REPO => Ok(crate::redis::install::installed(platform)
            || !platform
                .installed_packages(&["redis", "redis-server"])?
                .is_empty()),
        _ => Ok(false),
    }
}

fn has_ferrum_software(platform: &dyn Platform, name: &str) -> anyhow::Result<bool> {
    Ok(has_source(platform, name)? && software_installed(platform, name)?)
}

fn installed_package_labels(platform: &dyn Platform) -> anyhow::Result<Vec<&'static str>> {
    let mut labels = Vec::new();
    if has_ferrum_software(platform, NGINX_REPO)? {
        labels.push("nginx");
    }
    if has_ferrum_software(platform, PGDG_REPO)? {
        labels.push("PostgreSQL");
    }
    if has_ferrum_software(platform, REDIS_REPO)? {
        labels.push("Redis");
    }
    Ok(labels)
}

fn upgrade_nginx(platform: &dyn Platform) -> anyhow::Result<()> {
    if !has_ferrum_software(platform, NGINX_REPO)? {
        return Ok(());
    }
    platform.upgrade_packages(&["nginx"])?;
    platform.service(ServiceAction::Restart, NGINX_UNIT)?;
    Ok(())
}

fn upgrade_postgres(platform: &dyn Platform) -> anyhow::Result<()> {
    if !has_source(platform, PGDG_REPO)? {
        return Ok(());
    }
    let Some(major) = platform.postgres_major_installed() else {
        return Ok(());
    };
    let mut packages = vec![
        crate::postgres::install::package(major),
        format!("postgresql-client-{major}"),
    ];
    let ext_candidates: Vec<String> = crate::postgres::PACKAGED
        .iter()
        .map(|(_, suffix)| crate::postgres::install::extension_package(major, suffix))
        .collect();
    let ext_refs: Vec<&str> = ext_candidates.iter().map(String::as_str).collect();
    if !ext_refs.is_empty() {
        packages.extend(platform.installed_packages(&ext_refs)?);
    }
    let refs: Vec<&str> = packages.iter().map(String::as_str).collect();
    platform.upgrade_packages(&refs)?;
    platform.service(ServiceAction::Restart, &pg_cluster_unit(major))?;
    Ok(())
}

async fn upgrade_redis(state: &State, platform: Arc<dyn Platform>) -> anyhow::Result<()> {
    let units: Vec<String> = crate::redis::list(state)
        .await?
        .into_iter()
        .map(|instance| crate::redis::unit_name(&instance.app_slug))
        .collect();
    tokio::task::spawn_blocking(move || {
        if !has_ferrum_software(platform.as_ref(), REDIS_REPO)? {
            return Ok(());
        }
        platform.upgrade_packages(&["redis", "redis-server", "redis-tools"])?;
        for unit in &units {
            platform.service(ServiceAction::Restart, unit)?;
        }
        Ok(())
    })
    .await?
}

async fn icu_for_dotnet(
    state: &State,
    platform: Arc<dyn Platform>,
    release: &'static KnownRelease,
) -> anyhow::Result<()> {
    let dotnet_apps: Vec<crate::apps::App> = crate::apps::list(state)
        .await?
        .into_iter()
        .filter(|app| app.runtime == RuntimeKind::Dotnet || app.toolchain == RuntimeKind::Dotnet)
        .collect();
    if dotnet_apps.is_empty() {
        return Ok(());
    }
    let units: Vec<String> = dotnet_apps
        .iter()
        .filter(|app| app.current_release_id.is_some())
        .flat_map(|app| app.command_processes().map(move |p| p.unit_name(&app.slug)))
        .collect();
    tokio::task::spawn_blocking(move || {
        if platform.installed_packages(&[release.icu])?.is_empty() {
            platform.install_packages(&[release.icu])?;
        }
        for unit in &units {
            let _ = platform.service(ServiceAction::ResetFailed, unit);
            platform.service(ServiceAction::Restart, unit)?;
        }
        Ok(())
    })
    .await?
}

fn ufw_conf_enabled(text: &str) -> bool {
    let mut enabled = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=')
            && key.trim() == "ENABLED"
        {
            let value = value.split('#').next().unwrap_or("").trim();
            let value = value.trim_matches(['"', '\'']);
            enabled = value.eq_ignore_ascii_case("yes");
        }
    }
    enabled
}

fn check_firewall(platform: &dyn Platform) -> anyhow::Result<()> {
    let status = platform.ufw_status();
    let enabled = platform
        .read_file(Path::new(UFW_CONF))?
        .is_some_and(|text| ufw_conf_enabled(&text));
    if !enabled {
        return Ok(());
    }
    match status {
        Ok(Some(_)) => Ok(()),
        Ok(None) => anyhow::bail!("ufw is configured as enabled but reports inactive"),
        Err(err) => {
            Err(anyhow::Error::new(err)
                .context("ufw is configured as enabled but could not be read"))
        }
    }
}

fn broken_source_lines(
    platform: &dyn Platform,
    release: &'static KnownRelease,
) -> anyhow::Result<()> {
    let dir = Path::new(SOURCES_DIR);
    for entry in platform.list_dir(dir)? {
        if !entry.ends_with(".list") {
            continue;
        }
        let path = dir.join(&entry);
        let Some(contents) = platform.read_file(&path)? else {
            continue;
        };
        if !contents.lines().any(is_empty_codename_line) {
            continue;
        }
        let kept: Vec<&str> = contents
            .lines()
            .filter(|line| !is_empty_codename_line(line))
            .collect();
        let has_active = kept.iter().any(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        });
        if has_active {
            let mut cleaned = kept.join("\n");
            cleaned.push('\n');
            platform.write_file(&path, &cleaned, 0o644)?;
        } else {
            let repo = entry.strip_suffix(".list").unwrap_or("");
            if software_installed(platform, repo)?
                && let Some(line) = repo_line(repo, release)
            {
                platform.write_apt_source(repo, &line)?;
            } else {
                platform.remove_file(&path)?;
            }
        }
    }
    platform.apt_update()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::processes::NewProcess;
    use crate::apps::tests::{new_app, state};
    use crate::deploy::tests::commit;
    use crate::deploy::{Ctx, Deployer, Outcome as DeployOutcome, Trigger, by_id};
    use crate::github::Api;
    use crate::release::HostRelease;
    use crate::runtime::toolchain::Store;
    use ferrum_platform::ubuntu::{REDIS_SERVER, apt_list_path, apt_sources_path, keyring_path};
    use ferrum_platform::{FakePlatform, known_release};
    use std::time::Duration;

    fn release(codename: &str) -> &'static KnownRelease {
        known_release(codename).unwrap()
    }

    fn gate_for(codename: &str) -> Gate {
        Gate::new(HostRelease::from_known(release(codename)))
    }

    fn unknown_gate() -> Gate {
        Gate::new(HostRelease {
            version: "25.10".into(),
            codename: "questing".into(),
            pretty_name: "Ubuntu 25.10".into(),
            known: None,
        })
    }

    fn disabled_sources(uri: &str, suite: &str, component: &str) -> String {
        format!(
            "# disabled on upgrade to resolute\nTypes: deb\nURIs: {uri}\nSuites: {suite}\nComponents: {component}\nEnabled: no\n"
        )
    }

    fn put_disabled_ferrum_sources(p: &FakePlatform) {
        p.write_file(&keyring_path("nginx"), "nginx-key", 0o644)
            .unwrap();
        p.write_file(&keyring_path("pgdg"), "pgdg-key", 0o644)
            .unwrap();
        p.write_file(&keyring_path("redis"), "redis-key", 0o644)
            .unwrap();
        p.write_file(
            &apt_sources_path("nginx"),
            &disabled_sources("https://nginx.org/packages/ubuntu", "noble", "nginx"),
            0o644,
        )
        .unwrap();
        p.write_file(
            &apt_sources_path("pgdg"),
            &disabled_sources(
                "https://apt.postgresql.org/pub/repos/apt",
                "noble-pgdg",
                "main",
            ),
            0o644,
        )
        .unwrap();
        p.write_file(
            &apt_sources_path("redis"),
            &disabled_sources("https://packages.redis.io/deb", "noble", "main"),
            0o644,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn stored_noble_and_detected_resolute_makes_a_repair_due() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        state.set_setting(RELEASE_KEY, "noble").await.unwrap();

        let repair = plan(&state, &p, &gate_for("resolute"))
            .await
            .unwrap()
            .expect("repair should be due");
        assert_eq!(repair.from.as_deref(), Some("noble"));
        assert_eq!(repair.to, "resolute");
        assert_eq!(
            repair.steps,
            vec![
                (Step::NginxSource, StepState::Pending),
                (Step::PostgresSource, StepState::Pending),
                (Step::RedisSource, StepState::Pending),
                (Step::BrokenSourceLines, StepState::Pending),
                (Step::NginxUpgrade, StepState::Pending),
                (Step::PostgresUpgrade, StepState::Pending),
                (Step::RedisUpgrade, StepState::Pending),
                (Step::IcuForDotnet, StepState::Pending),
                (Step::Firewall, StepState::Pending),
            ]
        );
        assert_eq!(
            stored_release(&state).await.unwrap().as_deref(),
            Some("noble")
        );
        assert_eq!(current(&state).await.unwrap(), Some(repair));
    }

    #[tokio::test]
    async fn first_start_stores_the_release_and_repairs_only_when_sources_are_disabled_or_broken() {
        let (_d1, healthy_state) = state().await;
        let healthy = FakePlatform::new();
        healthy
            .write_file(
                &apt_list_path("nginx"),
                "deb [signed-by=/etc/apt/keyrings/nginx.asc] https://nginx.org/packages/ubuntu resolute nginx\n",
                0o644,
            )
            .unwrap();
        let none = plan(&healthy_state, &healthy, &gate_for("resolute"))
            .await
            .unwrap();
        assert_eq!(none, None);
        assert_eq!(
            stored_release(&healthy_state).await.unwrap().as_deref(),
            Some("resolute")
        );
        assert_eq!(current(&healthy_state).await.unwrap(), None);

        let (_d2, disabled_state) = state().await;
        let disabled = FakePlatform::new();
        disabled
            .write_file(
                &apt_sources_path("nginx"),
                &disabled_sources("https://nginx.org/packages/ubuntu", "noble", "nginx"),
                0o644,
            )
            .unwrap();
        let due = plan(&disabled_state, &disabled, &gate_for("resolute"))
            .await
            .unwrap()
            .expect("disabled nginx.sources should schedule a repair");
        assert_eq!(due.from, None);
        assert_eq!(due.to, "resolute");
        assert_eq!(
            stored_release(&disabled_state).await.unwrap().as_deref(),
            Some("resolute")
        );

        let (_d3, broken_state) = state().await;
        let broken = FakePlatform::new();
        broken
            .write_file(
                &apt_list_path("redis"),
                "deb [signed-by=/etc/apt/keyrings/redis.asc] https://packages.redis.io/deb  main\n",
                0o644,
            )
            .unwrap();
        let due_broken = plan(&broken_state, &broken, &gate_for("resolute"))
            .await
            .unwrap()
            .expect("empty-codename redis.list should schedule a repair");
        assert_eq!(due_broken.to, "resolute");
    }

    #[tokio::test]
    async fn an_unknown_release_stores_nothing_and_starts_no_repair() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.write_file(
            &apt_sources_path("nginx"),
            &disabled_sources("https://nginx.org/packages/ubuntu", "noble", "nginx"),
            0o644,
        )
        .unwrap();
        let gate = unknown_gate();

        assert_eq!(plan(&state, p.as_ref(), &gate).await.unwrap(), None);
        let outcome = run(&state, p.clone(), &gate).await.unwrap();
        assert_eq!(outcome, Outcome::default());
        assert_eq!(stored_release(&state).await.unwrap(), None);
        assert_eq!(current(&state).await.unwrap(), None);
        assert!(p.calls_matching("write_apt_source").is_empty());
        assert!(p.calls_matching("apt_update").is_empty());
    }

    #[tokio::test]
    async fn a_stored_repair_with_one_failed_step_runs_only_that_step_at_the_next_start() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        put_disabled_ferrum_sources(&p);
        state.set_setting(RELEASE_KEY, "noble").await.unwrap();
        save_repair(
            &state,
            &Repair {
                from: Some("noble".into()),
                to: "resolute".into(),
                steps: vec![
                    (Step::NginxSource, StepState::Done),
                    (
                        Step::PostgresSource,
                        StepState::Failed {
                            error: "previous failure".into(),
                        },
                    ),
                    (Step::RedisSource, StepState::Done),
                    (Step::BrokenSourceLines, StepState::Done),
                ],
            },
        )
        .await
        .unwrap();

        let outcome = run(&state, p.clone(), &gate_for("resolute")).await.unwrap();
        assert_eq!(outcome.done, vec![Step::PostgresSource]);
        assert!(outcome.failed.is_empty());
        assert_eq!(
            p.calls_matching("write_apt_source"),
            vec![
                "write_apt_source pgdg https://apt.postgresql.org/pub/repos/apt resolute-pgdg main"
                    .to_string()
            ]
        );
        assert!(p.calls_matching("apt_update").is_empty());
        assert!(p.removed(&apt_sources_path("pgdg").to_string_lossy()));
        assert!(p.file_exists(&apt_sources_path("nginx")));
        assert!(p.file_exists(&apt_sources_path("redis")));
        assert_eq!(
            stored_release(&state).await.unwrap().as_deref(),
            Some("resolute")
        );
        assert_eq!(current(&state).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_failed_source_step_still_runs_the_rest_records_the_failure_and_keeps_the_old_release()
     {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        put_disabled_ferrum_sources(&p);
        state.set_setting(RELEASE_KEY, "noble").await.unwrap();
        p.fail_next("write_apt_source pgdg");

        let outcome = run(&state, p.clone(), &gate_for("resolute")).await.unwrap();
        assert_eq!(
            outcome.done,
            vec![
                Step::NginxSource,
                Step::RedisSource,
                Step::BrokenSourceLines,
                Step::NginxUpgrade,
                Step::RedisUpgrade,
                Step::IcuForDotnet,
                Step::Firewall,
            ]
        );
        assert_eq!(outcome.failed.len(), 1);
        assert_eq!(outcome.failed[0].0, Step::PostgresSource);

        let saved = current(&state)
            .await
            .unwrap()
            .expect("host.repair should remain stored while a step is failed");
        assert_eq!(saved.steps[0], (Step::NginxSource, StepState::Done));
        assert!(matches!(
            saved.steps[1],
            (Step::PostgresSource, StepState::Failed { .. })
        ));
        assert_eq!(saved.steps[2], (Step::RedisSource, StepState::Done));
        assert_eq!(saved.steps[3], (Step::BrokenSourceLines, StepState::Done));
        assert_eq!(saved.steps[4], (Step::NginxUpgrade, StepState::Done));
        assert_eq!(saved.steps[5], (Step::PostgresUpgrade, StepState::Pending));
        assert_eq!(saved.steps[6], (Step::RedisUpgrade, StepState::Done));
        assert_eq!(saved.steps[7], (Step::IcuForDotnet, StepState::Done));
        assert_eq!(saved.steps[8], (Step::Firewall, StepState::Done));
        assert_eq!(
            stored_release(&state).await.unwrap().as_deref(),
            Some("noble")
        );
        assert!(p.file_exists(&apt_sources_path("pgdg")));
        assert!(p.removed(&apt_sources_path("nginx").to_string_lossy()));
        assert!(p.removed(&apt_sources_path("redis").to_string_lossy()));
    }

    #[tokio::test]
    async fn a_missing_redis_source_counts_as_done_without_touching_apt() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        step(&state, p.clone(), release("resolute"), Step::RedisSource)
            .await
            .unwrap();
        assert!(p.calls().is_empty());
        assert!(!p.file_exists(&apt_list_path("redis")));
    }

    #[tokio::test]
    async fn apt_actions_and_deploys_wait_while_a_repair_holds_the_gate() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.write_file(
            &apt_sources_path("nginx"),
            &disabled_sources("https://nginx.org/packages/ubuntu", "noble", "nginx"),
            0o644,
        )
        .unwrap();
        state.set_setting(RELEASE_KEY, "noble").await.unwrap();

        let mut new = new_app("ledger", &[("/", "main", false)]);
        new.processes = vec![NewProcess::folder("web", "dist")];
        let app = crate::apps::create(&state, new).await.unwrap();
        crate::apps::provision::provision(&state, p.as_ref(), &app)
            .await
            .unwrap();

        let gate = gate_for("resolute");
        let pause = p.gate("apt_update");

        let repair = {
            let state = state.clone();
            let p = p.clone();
            let gate = gate.clone();
            tokio::spawn(async move { run(&state, p, &gate).await })
        };

        for _ in 0..500 {
            if !p.calls_matching("apt_update").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(p.calls_matching("apt_update").len(), 1);

        let apt_waiter = {
            let gate = gate.clone();
            tokio::spawn(async move {
                let (_guard, rel) = gate.apt().await.unwrap();
                rel.codename
            })
        };
        let settled_waiter = {
            let gate = gate.clone();
            tokio::spawn(async move {
                gate.settled().await;
            })
        };

        let mut ctx = Ctx::new(
            state.clone(),
            p.clone(),
            Api::at("http://127.0.0.1:1").with_fixed_token("ghs_fixed"),
            crate::http::client(),
            Store::at("/var/lib/ferrum/runtimes"),
            gate.clone(),
        );
        ctx.health_interval = Duration::from_millis(20);
        ctx.settle = Duration::from_millis(20);
        let deployer = Deployer::start(ctx);
        let deploy = deployer
            .enqueue(&app, Trigger::Manual, "main", &commit("a1b2c3d"))
            .await
            .unwrap();

        for _ in 0..10 {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !apt_waiter.is_finished(),
            "gate.apt() must wait during repair"
        );
        assert!(
            !settled_waiter.is_finished(),
            "gate.settled() must wait during repair"
        );
        assert!(
            p.calls_matching("git_clone").is_empty(),
            "deploy must wait until the repair finishes"
        );

        pause.open();

        let outcome = repair.await.unwrap().unwrap();
        assert!(outcome.failed.is_empty());
        assert_eq!(apt_waiter.await.unwrap(), "resolute");
        settled_waiter.await.unwrap();

        for _ in 0..500 {
            let d = by_id(&state, &deploy.id).await.unwrap().unwrap();
            if d.outcome.is_some() {
                assert_eq!(d.outcome, Some(DeployOutcome::Live));
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("deploy did not finish after repair released the gate");
    }

    #[tokio::test]
    async fn source_steps_rewrite_ferrum_sources_for_resolute_with_keyrings_and_remove_disabled_copies()
     {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        put_disabled_ferrum_sources(&p);
        state.set_setting(RELEASE_KEY, "noble").await.unwrap();

        let outcome = run(&state, p.clone(), &gate_for("resolute")).await.unwrap();
        assert!(outcome.failed.is_empty());
        assert_eq!(
            p.written(&apt_list_path("nginx").to_string_lossy())
                .as_deref(),
            Some(
                "deb [signed-by=/etc/apt/keyrings/nginx.asc] https://nginx.org/packages/ubuntu resolute nginx\n"
            )
        );
        assert_eq!(
            p.written(&apt_list_path("pgdg").to_string_lossy())
                .as_deref(),
            Some(
                "deb [signed-by=/etc/apt/keyrings/pgdg.asc] https://apt.postgresql.org/pub/repos/apt resolute-pgdg main\n"
            )
        );
        assert_eq!(
            p.written(&apt_list_path("redis").to_string_lossy())
                .as_deref(),
            Some(
                "deb [signed-by=/etc/apt/keyrings/redis.asc] https://packages.redis.io/deb resolute main\n"
            )
        );
        for name in ["nginx", "pgdg", "redis"] {
            let path = apt_sources_path(name);
            assert!(
                p.removed(&path.to_string_lossy()),
                "{name}.sources should be removed"
            );
            assert!(!p.file_exists(&path));
        }
        assert!(p.calls_matching("fetch_apt_key").is_empty());
        assert_eq!(p.calls_matching("apt_update").len(), 1);
    }

    #[tokio::test]
    async fn broken_source_lines_removes_empty_codename_entries_and_rewrites_installed_sources() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.write_file(&keyring_path("redis"), "redis-key", 0o644)
            .unwrap();
        p.write_file(&keyring_path("pgdg"), "pgdg-key", 0o644)
            .unwrap();
        p.write_file(
            &apt_list_path("redis"),
            "deb [signed-by=/etc/apt/keyrings/redis.asc] https://packages.redis.io/deb  main\n",
            0o644,
        )
        .unwrap();
        p.write_file(
            &apt_list_path("pgdg"),
            "deb [signed-by=/etc/apt/keyrings/pgdg.asc] https://apt.postgresql.org/pub/repos/apt -pgdg main\n",
            0o644,
        )
        .unwrap();
        p.write_file(
            &apt_list_path("nginx"),
            "deb [signed-by=/etc/apt/keyrings/nginx.asc] https://nginx.org/packages/ubuntu  nginx\n",
            0o644,
        )
        .unwrap();
        p.write_file(Path::new(REDIS_SERVER), "", 0o755).unwrap();
        p.set_postgres_major(18);

        step(
            &state,
            p.clone(),
            release("resolute"),
            Step::BrokenSourceLines,
        )
        .await
        .unwrap();

        assert_eq!(
            p.written(&apt_list_path("redis").to_string_lossy())
                .as_deref(),
            Some(
                "deb [signed-by=/etc/apt/keyrings/redis.asc] https://packages.redis.io/deb resolute main\n"
            )
        );
        assert_eq!(
            p.written(&apt_list_path("pgdg").to_string_lossy())
                .as_deref(),
            Some(
                "deb [signed-by=/etc/apt/keyrings/pgdg.asc] https://apt.postgresql.org/pub/repos/apt resolute-pgdg main\n"
            )
        );
        assert!(p.removed(&apt_list_path("nginx").to_string_lossy()));
        assert_eq!(p.calls_matching("apt_update").len(), 1);
    }

    #[tokio::test]
    async fn failed_apt_update_fails_broken_source_lines_and_leaves_upgrade_steps_pending() {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum TestStep {
            NginxSource,
            PostgresSource,
            RedisSource,
            BrokenSourceLines,
            NginxUpgrade,
        }

        fn test_source(s: TestStep) -> Option<TestStep> {
            match s {
                TestStep::NginxUpgrade => Some(TestStep::NginxSource),
                _ => None,
            }
        }

        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.write_file(&keyring_path("nginx"), "nginx-key", 0o644)
            .unwrap();
        p.write_file(
            &apt_sources_path("nginx"),
            &disabled_sources("https://nginx.org/packages/ubuntu", "noble", "nginx"),
            0o644,
        )
        .unwrap();
        p.fail_next("apt_update");

        let mut steps = vec![
            (TestStep::NginxSource, StepState::Pending),
            (TestStep::PostgresSource, StepState::Pending),
            (TestStep::RedisSource, StepState::Pending),
            (TestStep::BrokenSourceLines, StepState::Pending),
            (TestStep::NginxUpgrade, StepState::Pending),
        ];
        let upgrade_runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let first = run_steps(
            &mut steps,
            TestStep::BrokenSourceLines,
            test_source,
            |s| {
                let state = state.clone();
                let p = p.clone();
                let upgrade_runs = upgrade_runs.clone();
                async move {
                    match s {
                        TestStep::NginxSource => {
                            step(&state, p, release("resolute"), Step::NginxSource).await
                        }
                        TestStep::PostgresSource => {
                            step(&state, p, release("resolute"), Step::PostgresSource).await
                        }
                        TestStep::RedisSource => {
                            step(&state, p, release("resolute"), Step::RedisSource).await
                        }
                        TestStep::BrokenSourceLines => {
                            step(&state, p, release("resolute"), Step::BrokenSourceLines).await
                        }
                        TestStep::NginxUpgrade => {
                            upgrade_runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Ok(())
                        }
                    }
                }
            },
            |_| async { Ok(()) },
        )
        .await
        .unwrap();

        assert_eq!(steps[0], (TestStep::NginxSource, StepState::Done));
        assert!(matches!(
            steps[3],
            (TestStep::BrokenSourceLines, StepState::Failed { .. })
        ));
        assert_eq!(steps[4], (TestStep::NginxUpgrade, StepState::Pending));
        assert_eq!(upgrade_runs.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(first.failed.len(), 1);
        assert_eq!(first.failed[0].0, TestStep::BrokenSourceLines);

        let second = run_steps(
            &mut steps,
            TestStep::BrokenSourceLines,
            test_source,
            |s| {
                let state = state.clone();
                let p = p.clone();
                let upgrade_runs = upgrade_runs.clone();
                async move {
                    match s {
                        TestStep::NginxSource => {
                            step(&state, p, release("resolute"), Step::NginxSource).await
                        }
                        TestStep::PostgresSource => {
                            step(&state, p, release("resolute"), Step::PostgresSource).await
                        }
                        TestStep::RedisSource => {
                            step(&state, p, release("resolute"), Step::RedisSource).await
                        }
                        TestStep::BrokenSourceLines => {
                            step(&state, p, release("resolute"), Step::BrokenSourceLines).await
                        }
                        TestStep::NginxUpgrade => {
                            upgrade_runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Ok(())
                        }
                    }
                }
            },
            |_| async { Ok(()) },
        )
        .await
        .unwrap();

        assert!(second.failed.is_empty());
        assert_eq!(
            second.done,
            vec![TestStep::BrokenSourceLines, TestStep::NginxUpgrade]
        );
        assert_eq!(upgrade_runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn start_refreshes_the_redis_key_when_its_source_exists_and_carries_on_when_fetch_fails()
    {
        let (_d1, s1) = state().await;
        let with_redis = Arc::new(FakePlatform::new());
        s1.set_setting(RELEASE_KEY, "noble").await.unwrap();
        with_redis
            .write_file(
                &apt_list_path("redis"),
                "deb [signed-by=/etc/apt/keyrings/redis.asc] https://packages.redis.io/deb noble main\n",
                0o644,
            )
            .unwrap();
        start(&s1, with_redis.clone(), &gate_for("noble"))
            .await
            .unwrap();
        assert_eq!(
            with_redis.calls_matching("fetch_apt_key"),
            vec![format!("fetch_apt_key redis {REDIS_KEY_URL}")]
        );

        let (_d2, s2) = state().await;
        let without_redis = Arc::new(FakePlatform::new());
        s2.set_setting(RELEASE_KEY, "noble").await.unwrap();
        without_redis
            .write_file(
                &apt_list_path("nginx"),
                "deb [signed-by=/etc/apt/keyrings/nginx.asc] https://nginx.org/packages/ubuntu noble nginx\n",
                0o644,
            )
            .unwrap();
        start(&s2, without_redis.clone(), &gate_for("noble"))
            .await
            .unwrap();
        assert!(without_redis.calls_matching("fetch_apt_key").is_empty());

        let (_d3, s3) = state().await;
        let on_unknown = Arc::new(FakePlatform::new());
        on_unknown
            .write_file(
                &apt_list_path("redis"),
                "deb [signed-by=/etc/apt/keyrings/redis.asc] https://packages.redis.io/deb noble main\n",
                0o644,
            )
            .unwrap();
        start(&s3, on_unknown.clone(), &unknown_gate())
            .await
            .unwrap();
        assert!(on_unknown.calls_matching("fetch_apt_key").is_empty());

        let (_d4, s4) = state().await;
        let fetch_fails = Arc::new(FakePlatform::new());
        put_disabled_ferrum_sources(&fetch_fails);
        s4.set_setting(RELEASE_KEY, "noble").await.unwrap();
        fetch_fails.fail_next("fetch_apt_key");
        let outcome = start(&s4, fetch_fails.clone(), &gate_for("resolute"))
            .await
            .unwrap();
        assert!(outcome.failed.is_empty());
        assert_eq!(fetch_fails.calls_matching("fetch_apt_key").len(), 1);
        assert_eq!(
            stored_release(&s4).await.unwrap().as_deref(),
            Some("resolute")
        );
        assert!(
            fetch_fails
                .written(&apt_list_path("redis").to_string_lossy())
                .as_deref()
                == Some(
                    "deb [signed-by=/etc/apt/keyrings/redis.asc] https://packages.redis.io/deb resolute main\n"
                )
        );
        assert_eq!(fetch_fails.calls_matching("apt_update").len(), 1);

        let (_d5, s5) = state().await;
        let ordered = Arc::new(FakePlatform::new());
        put_disabled_ferrum_sources(&ordered);
        s5.set_setting(RELEASE_KEY, "noble").await.unwrap();
        start(&s5, ordered.clone(), &gate_for("resolute"))
            .await
            .unwrap();
        let calls = ordered.calls();
        let key = calls
            .iter()
            .position(|c| c == &format!("fetch_apt_key redis {REDIS_KEY_URL}"))
            .unwrap();
        let update = calls.iter().position(|c| c == "apt_update").unwrap();
        assert!(
            key < update,
            "key refresh must precede apt_update: {calls:#?}"
        );
    }

    #[tokio::test]
    async fn postgres_upgrade_upgrades_only_the_installed_major_and_restarts_once() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.write_file(
            &apt_list_path("pgdg"),
            "deb [signed-by=/etc/apt/keyrings/pgdg.asc] https://apt.postgresql.org/pub/repos/apt resolute-pgdg main\n",
            0o644,
        )
        .unwrap();
        p.set_postgres_major(16);
        p.answer_installed(&[
            "postgresql-16",
            "postgresql-client-16",
            "postgresql-16-pgvector",
        ]);

        step(
            &state,
            p.clone(),
            release("resolute"),
            Step::PostgresUpgrade,
        )
        .await
        .unwrap();

        assert_eq!(
            p.calls_matching("upgrade_packages"),
            vec![
                "upgrade_packages postgresql-16 postgresql-client-16 postgresql-16-pgvector"
                    .to_string()
            ]
        );
        assert!(p.calls_matching("install_packages").is_empty());
        assert_eq!(
            p.calls_matching("service restart"),
            vec!["service restart postgresql@16-main".to_string()]
        );

        let without_ext = Arc::new(FakePlatform::new());
        without_ext
            .write_file(
                &apt_list_path("pgdg"),
                "deb [signed-by=/etc/apt/keyrings/pgdg.asc] https://apt.postgresql.org/pub/repos/apt resolute-pgdg main\n",
                0o644,
            )
            .unwrap();
        without_ext.set_postgres_major(16);

        step(
            &state,
            without_ext.clone(),
            release("resolute"),
            Step::PostgresUpgrade,
        )
        .await
        .unwrap();

        assert_eq!(
            without_ext.calls_matching("upgrade_packages"),
            vec!["upgrade_packages postgresql-16 postgresql-client-16".to_string()]
        );
        assert_eq!(
            without_ext.calls_matching("service restart"),
            vec!["service restart postgresql@16-main".to_string()]
        );
    }

    #[tokio::test]
    async fn nginx_upgrade_is_done_with_no_apt_call_without_nginx_org_nginx() {
        let (_d, state) = state().await;
        let absent = Arc::new(FakePlatform::new());
        step(
            &state,
            absent.clone(),
            release("resolute"),
            Step::NginxUpgrade,
        )
        .await
        .unwrap();
        assert!(absent.calls().is_empty());

        let distro_only = Arc::new(FakePlatform::new());
        distro_only.answer_installed(&["nginx"]);
        step(
            &state,
            distro_only.clone(),
            release("resolute"),
            Step::NginxUpgrade,
        )
        .await
        .unwrap();
        assert!(distro_only.calls().is_empty());
    }

    #[tokio::test]
    async fn failed_postgres_source_keeps_postgres_upgrade_pending_until_the_next_start() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.write_file(&keyring_path("pgdg"), "pgdg-key", 0o644)
            .unwrap();
        p.write_file(
            &apt_sources_path("pgdg"),
            &disabled_sources(
                "https://apt.postgresql.org/pub/repos/apt",
                "noble-pgdg",
                "main",
            ),
            0o644,
        )
        .unwrap();
        p.set_postgres_major(16);
        state.set_setting(RELEASE_KEY, "noble").await.unwrap();
        p.fail_next("write_apt_source pgdg");

        let first = run(&state, p.clone(), &gate_for("resolute")).await.unwrap();
        assert_eq!(first.failed.len(), 1);
        assert_eq!(first.failed[0].0, Step::PostgresSource);
        assert!(p.calls_matching("upgrade_packages").is_empty());
        assert!(p.calls_matching("service restart").is_empty());
        let saved = current(&state).await.unwrap().unwrap();
        assert!(
            saved
                .steps
                .iter()
                .any(|(s, st)| { *s == Step::PostgresUpgrade && *st == StepState::Pending })
        );
        assert_eq!(
            stored_release(&state).await.unwrap().as_deref(),
            Some("noble")
        );

        let before_retry = p.calls().len();
        let second = run(&state, p.clone(), &gate_for("resolute")).await.unwrap();
        assert!(second.failed.is_empty());
        assert!(second.done.contains(&Step::PostgresSource));
        assert!(second.done.contains(&Step::PostgresUpgrade));
        assert_eq!(current(&state).await.unwrap(), None);
        assert_eq!(
            stored_release(&state).await.unwrap().as_deref(),
            Some("resolute")
        );

        let retry_calls = &p.calls()[before_retry..];
        let write = retry_calls
            .iter()
            .position(|c| c.starts_with("write_apt_source pgdg "))
            .unwrap();
        let update = retry_calls.iter().position(|c| c == "apt_update").unwrap();
        let upgrade = retry_calls
            .iter()
            .position(|c| c == "upgrade_packages postgresql-16 postgresql-client-16")
            .unwrap();
        let restart = retry_calls
            .iter()
            .position(|c| c == "service restart postgresql@16-main")
            .unwrap();
        assert!(
            write < update && update < upgrade && upgrade < restart,
            "{retry_calls:#?}"
        );
    }

    #[tokio::test]
    async fn icu_step_installs_the_releases_icu_and_restarts_only_dotnet_apps() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());

        let mut bun_new = new_app("site", &[("/", "main", false)]);
        bun_new.runtime = RuntimeKind::Bun;
        bun_new.toolchain = RuntimeKind::Bun;
        bun_new.runtime_version = "1.2.3".into();
        let bun_app = crate::apps::create(&state, bun_new).await.unwrap();
        let bun_rel = crate::deploy::releases::record(
            &state,
            &bun_app,
            Path::new("/var/lib/ferrum/apps/site/releases/r1"),
            "main",
            "1111111111111111111111111111111111111111",
            None,
        )
        .await
        .unwrap();
        crate::deploy::releases::set_current(&state, &bun_app.id, Some(&bun_rel.id))
            .await
            .unwrap();

        step(&state, p.clone(), release("resolute"), Step::IcuForDotnet)
            .await
            .unwrap();
        assert!(p.calls().is_empty());

        let mut dotnet_new = new_app("api", &[("/", "main", false)]);
        dotnet_new.runtime = RuntimeKind::Dotnet;
        dotnet_new.toolchain = RuntimeKind::Dotnet;
        dotnet_new.runtime_version = "10.0".into();
        dotnet_new.processes = vec![NewProcess::web("dotnet out/Api.dll", None)];
        let dotnet_app = crate::apps::create(&state, dotnet_new).await.unwrap();
        let dotnet_rel = crate::deploy::releases::record(
            &state,
            &dotnet_app,
            Path::new("/var/lib/ferrum/apps/api/releases/r1"),
            "main",
            "2222222222222222222222222222222222222222",
            None,
        )
        .await
        .unwrap();
        crate::deploy::releases::set_current(&state, &dotnet_app.id, Some(&dotnet_rel.id))
            .await
            .unwrap();

        step(&state, p.clone(), release("resolute"), Step::IcuForDotnet)
            .await
            .unwrap();

        assert_eq!(
            p.calls_matching("install_packages"),
            vec!["install_packages libicu78".to_string()]
        );
        assert_eq!(
            p.calls_matching("service restart"),
            vec!["service restart ferrum-app-api-web".to_string()]
        );
        let calls = p.calls();
        let install = calls
            .iter()
            .position(|c| c == "install_packages libicu78")
            .unwrap();
        let restart = calls
            .iter()
            .position(|c| c == "service restart ferrum-app-api-web")
            .unwrap();
        assert!(install < restart, "{calls:#?}");
    }

    #[tokio::test]
    async fn firewall_step_fails_when_configured_enabled_but_inactive_or_unreadable() {
        let (_d, state) = state().await;

        let inactive = Arc::new(FakePlatform::new());
        inactive
            .write_file(Path::new(UFW_CONF), "ENABLED=yes\nLOGLEVEL=low\n", 0o644)
            .unwrap();
        let err = step(
            &state,
            inactive.clone(),
            release("resolute"),
            Step::Firewall,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("inactive"), "{err:#}");
        assert_eq!(inactive.calls_matching("ufw_status").len(), 1);

        let unreadable = Arc::new(FakePlatform::new());
        unreadable
            .write_file(Path::new(UFW_CONF), "ENABLED=yes\n", 0o644)
            .unwrap();
        unreadable.fail_next("ufw_status");
        assert!(
            step(
                &state,
                unreadable.clone(),
                release("resolute"),
                Step::Firewall
            )
            .await
            .is_err()
        );

        let active = Arc::new(FakePlatform::new());
        active
            .write_file(Path::new(UFW_CONF), "ENABLED=yes\n", 0o644)
            .unwrap();
        active.set_ufw(Some(Vec::new()));
        step(&state, active.clone(), release("resolute"), Step::Firewall)
            .await
            .unwrap();
        assert_eq!(active.calls_matching("ufw_status").len(), 1);

        let disabled = Arc::new(FakePlatform::new());
        disabled
            .write_file(Path::new(UFW_CONF), "ENABLED=no\n", 0o644)
            .unwrap();
        step(
            &state,
            disabled.clone(),
            release("resolute"),
            Step::Firewall,
        )
        .await
        .unwrap();
        assert_eq!(disabled.calls_matching("ufw_status").len(), 1);
    }

    #[tokio::test]
    async fn failed_postgres_upgrade_notifies_the_step_and_error() {
        let (_d, state) = state().await;
        let p = Arc::new(FakePlatform::new());
        p.write_file(&keyring_path("pgdg"), "pgdg-key", 0o644)
            .unwrap();
        p.write_file(
            &apt_sources_path("pgdg"),
            &disabled_sources(
                "https://apt.postgresql.org/pub/repos/apt",
                "noble-pgdg",
                "main",
            ),
            0o644,
        )
        .unwrap();
        p.set_postgres_major(16);
        state.set_setting(RELEASE_KEY, "noble").await.unwrap();
        p.fail_next("upgrade_packages postgresql-16");

        let outcome = run(&state, p.clone(), &gate_for("resolute")).await.unwrap();
        assert_eq!(outcome.failed.len(), 1);
        assert_eq!(outcome.failed[0].0, Step::PostgresUpgrade);
        let error = &outcome.failed[0].1;

        let listed = events::list(&state, 10, false).await.unwrap();
        assert_eq!(listed.len(), 1, "{listed:#?}");
        assert_eq!(listed[0].kind, Kind::UbuntuUpgrade.as_str());
        assert_eq!(
            listed[0].sentence,
            format!(
                "Ubuntu 26.04 upgrade: PostgreSQL upgrade failed — {error}. Ferrum will try again at its next start."
            )
        );
    }
}
