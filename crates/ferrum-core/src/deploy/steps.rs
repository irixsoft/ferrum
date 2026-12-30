use super::releases::{self, Release};
use super::run::{CPU_WEIGHT, Ctx, DISK_MIN_BYTES, IO_WEIGHT};
use super::{
    Commit, Deploy, DeployState, Outcome, Trigger, env_scan, log, maintenance, short, snapshots,
};
use crate::apps::provision::{self, app_dir, user_name, write_env};
use crate::apps::{self, App, env, packages};
use crate::events::{self, Kind};
use crate::github::commits;
use crate::manifest::{self, FileRecord, Manifest, TOML_NAME};
use crate::release::ReleaseError;
use crate::runtime::toolchain;
use crate::runtime::{Phase, RuntimeKind};
use crate::{postgres, runtime as rt};
use anyhow::{Context, bail};
use ferrum_platform::ubuntu::{GIT, SYSTEMD_UNIT_DIR};
use ferrum_platform::{Exit, RunSpec, ServiceAction, Stream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SYSTEM: &str = "system";
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
const FAILURE_TAIL: usize = 200;

pub struct Job {
    ctx: Ctx,
    app: App,
    deploy: Deploy,
    release_dir: Option<PathBuf>,
    swapped: bool,
    maintenance_on: bool,
    running: Vec<String>,
    stopped: Vec<String>,
    refused: bool,
    packages_installed: bool,
    previous: Option<Release>,
    before_manifest: Option<App>,
    follows: bool,
}

impl Job {
    pub fn new(ctx: Ctx, app: App, deploy: Deploy) -> Self {
        let running = app
            .command_processes()
            .map(|p| p.unit_name(&app.slug))
            .collect();
        Self {
            ctx,
            follows: app.follow_repo_file,
            app,
            deploy,
            release_dir: None,
            swapped: false,
            maintenance_on: false,
            running,
            stopped: Vec::new(),
            refused: false,
            packages_installed: false,
            previous: None,
            before_manifest: None,
        }
    }

    pub async fn pipeline(&mut self) -> anyhow::Result<Outcome> {
        self.ctx.gate.settled().await;
        if self.deploy.trigger == Trigger::Rollback {
            return self.rollback().await;
        }
        self.clone_step().await?;
        let dir = self
            .release_dir
            .clone()
            .expect("cloned before reading the manifest");
        self.manifest_step(&dir).await?;
        self.packages_step().await?;
        let runtime = rt::by_kind(self.app.toolchain);
        let toolchain_dir = self
            .ctx
            .toolchains
            .dir(self.app.toolchain, &self.app.runtime_version);
        if toolchain::uses_corepack(&self.app) {
            toolchain::complete(
                self.ctx.platform.as_ref(),
                &self.ctx.http,
                runtime,
                &toolchain_dir,
                &self.ctx.mirrors,
                &mut |_| {},
            )
            .await?;
        } else {
            toolchain::link(self.ctx.platform.as_ref(), runtime, &toolchain_dir)?;
        }
        self.command_step(DeployState::InstallingDeps, "install")
            .await?;
        self.command_step(DeployState::Building, "build").await?;
        self.migration_steps().await?;
        let dir = self.release_dir.clone().expect("cloned before swapping");
        let release = releases::record(
            &self.ctx.state,
            &self.app,
            &dir,
            &self.deploy.git_ref,
            self.deploy.commit_sha.as_deref().unwrap_or_default(),
            self.deploy.commit_message.as_deref(),
        )
        .await?;
        self.tail(release).await
    }

    async fn rollback(&mut self) -> anyhow::Result<Outcome> {
        let target_id = self
            .deploy
            .release_id
            .clone()
            .context("the rollback names no release")?;
        let target = releases::by_id(&self.ctx.state, &target_id)
            .await?
            .context("That release no longer exists.")?;
        if !releases::on_disk(self.ctx.platform.as_ref(), Path::new(&target.dir)) {
            bail!(
                "Release {} is no longer on disk; deploy {} again instead.",
                short(&target.commit_sha),
                target.git_ref
            );
        }
        let note = format!("rolling back to {}", short(&target.commit_sha));
        self.say(&format!(
            "Rolling back to {} ({})",
            short(&target.commit_sha),
            target.git_ref
        ))
        .await?;
        let target_dir = PathBuf::from(&target.dir);
        let manifest = if self.follows {
            let work = work_dir(&target_dir, &self.app.root);
            match manifest::read_dir(self.ctx.platform.as_ref(), &work) {
                Ok(found) => found,
                Err(e) => return self.refuse(format!("{e:#}")).await,
            }
        } else {
            None
        };
        let rollback_runtime = match self
            .resolve_rollback_runtime(&target, manifest.as_ref())
            .await?
        {
            Ok(rt) => rt,
            Err(reason) => return self.refuse(reason).await,
        };
        if let Some(m) = &manifest {
            if let Some(reason) = self.missing_target(m) {
                return self.refuse(reason).await;
            }
            if let Some(reason) = self.missing_variables(m).await? {
                return self.refuse(reason).await;
            }
            if rollback_runtime.is_none()
                && let Some(reason) = self.missing_toolchain(m).await?
            {
                return self.refuse(reason).await;
            }
        }
        for state in [
            DeployState::Cloning,
            DeployState::InstallingSystemPackages,
            DeployState::InstallingDeps,
            DeployState::Building,
            DeployState::Snapshotting,
        ] {
            self.skip(state, &note).await?;
        }
        let restore = match &self.deploy.restore_deploy_id {
            Some(deploy_id) => snapshots::for_deploy(&self.ctx.state, deploy_id).await?,
            None => Vec::new(),
        };
        if restore.is_empty() {
            self.skip(DeployState::MaintenanceOn, "no snapshot to restore")
                .await?;
            self.skip(DeployState::Migrating, "no snapshot to restore")
                .await?;
        } else {
            self.maintenance_on_step().await?;
            self.enter(DeployState::Migrating).await?;
            for snapshot in &restore {
                self.say(&format!(
                    "Restoring {} from the snapshot taken at {}",
                    snapshot.database, snapshot.taken_at
                ))
                .await?;
                snapshots::restore(&self.ctx.state, self.ctx.platform.as_ref(), &snapshot.id)
                    .await
                    .with_context(|| format!("restoring {}", snapshot.database))?;
            }
            super::note(
                &self.ctx.state,
                &self.deploy.id,
                DeployState::Migrating,
                &format!("restored {} snapshot(s)", restore.len()),
            )
            .await?;
        }
        self.apply_rollback_configuration(&target.git_ref, manifest, rollback_runtime)
            .await?;
        self.tail(target).await
    }

    async fn resolve_rollback_runtime(
        &self,
        target: &Release,
        manifest: Option<&Manifest>,
    ) -> anyhow::Result<Result<Option<RollbackRuntime>, String>> {
        let Some((recorded_kind, recorded_version)) = &target.runtime else {
            return Ok(Ok(None));
        };
        if let Some(m) = manifest.filter(|m| m.runtime.is_some() || m.version.is_some()) {
            let kind = m.runtime.unwrap_or(*recorded_kind);
            let Some(version) = m
                .version
                .as_deref()
                .or((kind == *recorded_kind).then_some(recorded_version.as_str()))
            else {
                return Ok(Err(format!(
                    "{TOML_NAME} names the runtime {kind} without a version; add `version`."
                )));
            };
            if toolchain::find(&self.ctx.state, kind, version)
                .await?
                .is_none()
            {
                return Ok(Err(missing_manifest_toolchain(kind, version)));
            }
            return Ok(Ok(Some(RollbackRuntime {
                kind,
                version: version.to_string(),
                from_manifest: true,
            })));
        }
        if toolchain::find(&self.ctx.state, *recorded_kind, recorded_version)
            .await?
            .is_none()
        {
            return Ok(Err(format!(
                "Release {} runs on {} {recorded_version}, which is not installed. Install it from System → Runtimes, then roll back again.",
                target.git_ref,
                recorded_kind.label()
            )));
        }
        Ok(Ok(Some(RollbackRuntime {
            kind: *recorded_kind,
            version: recorded_version.clone(),
            from_manifest: false,
        })))
    }

    async fn apply_rollback_configuration(
        &mut self,
        tag: &str,
        manifest: Option<Manifest>,
        rollback_runtime: Option<RollbackRuntime>,
    ) -> anyhow::Result<()> {
        if self.follows {
            match manifest {
                Some(mut manifest) => {
                    let origin = match &rollback_runtime {
                        Some(rt) => {
                            manifest.runtime = Some(rt.kind);
                            manifest.version = Some(rt.version.clone());
                            if rt.from_manifest {
                                RuntimeOrigin::ManifestAt(tag)
                            } else {
                                RuntimeOrigin::Release(tag)
                            }
                        }
                        None => RuntimeOrigin::ManifestAt(tag),
                    };
                    self.apply_manifest(&manifest, origin).await?;
                }
                None => {
                    self.say("No ferrum.toml in this tag; the configuration stays as it is")
                        .await?;
                    let empty = FileRecord::default();
                    if let Some(rt) = rollback_runtime
                        && (rt.kind, rt.version.as_str())
                            != (self.app.toolchain, self.app.runtime_version.as_str())
                    {
                        self.apply_rollback_runtime(tag, rt, Some(Some(empty)))
                            .await?;
                    } else {
                        apps::set_file_record(&self.ctx.state, &self.app.id, &empty).await?;
                        let mut recorded = self.app.clone();
                        recorded.file_record = Some(empty);
                        self.before_manifest = Some(std::mem::replace(&mut self.app, recorded));
                    }
                }
            }
            return Ok(());
        }

        if let Some(rt) = rollback_runtime
            && (rt.kind, rt.version.as_str())
                != (self.app.toolchain, self.app.runtime_version.as_str())
        {
            self.apply_rollback_runtime(tag, rt, None).await?;
        }
        Ok(())
    }

    async fn apply_rollback_runtime(
        &mut self,
        tag: &str,
        rt: RollbackRuntime,
        file_record: Option<Option<FileRecord>>,
    ) -> anyhow::Result<()> {
        let applied = apps::update(
            &self.ctx.state,
            &self.app.slug,
            apps::AppChanges {
                runtime: Some(rt.kind),
                toolchain: Some(rt.kind),
                runtime_version: Some(rt.version),
                file_record,
                ..apps::AppChanges::default()
            },
        )
        .await?;
        if let Some(line) = runtime_line(
            (self.app.toolchain, &self.app.runtime_version),
            (applied.toolchain, &applied.runtime_version),
            RuntimeOrigin::Release(tag),
        ) {
            self.say(&line).await?;
        }
        self.before_manifest = Some(std::mem::replace(&mut self.app, applied));
        write_env(&self.ctx.state, self.ctx.platform.as_ref(), &self.app).await
    }

    async fn apply_manifest(
        &mut self,
        manifest: &Manifest,
        origin: RuntimeOrigin<'_>,
    ) -> anyhow::Result<()> {
        let platform = self.ctx.platform.as_ref();
        let applied =
            match apps::apply_manifest(&self.ctx.state, platform, &self.app, manifest).await {
                Ok(applied) => applied,
                Err(e) => {
                    return self
                        .refuse(format!("{TOML_NAME} was not accepted: {e:#}"))
                        .await;
                }
            };
        self.say(&describe_manifest(manifest, &applied)).await?;
        if let Some(line) = runtime_line(
            (self.app.toolchain, &self.app.runtime_version),
            (applied.toolchain, &applied.runtime_version),
            origin,
        ) {
            self.say(&line).await?;
        }
        self.before_manifest = Some(std::mem::replace(&mut self.app, applied));
        write_env(&self.ctx.state, self.ctx.platform.as_ref(), &self.app).await
    }

    /// The tag's own description of the app, applied when the app followed its file as the
    /// deploy started. A file that names a process a domain or path still needs refuses the
    /// deploy before anything is touched.
    async fn manifest_step(&mut self, release_dir: &Path) -> anyhow::Result<()> {
        if !self.follows {
            return Ok(());
        }
        let work = work_dir(release_dir, &self.app.root);
        let found = manifest::read_dir(self.ctx.platform.as_ref(), &work);
        let manifest = match found {
            Ok(Some(manifest)) => manifest,
            Ok(None) => {
                self.say("No ferrum.toml in this tag; the configuration stays as it is")
                    .await?;
                let empty = FileRecord::default();
                apps::set_file_record(&self.ctx.state, &self.app.id, &empty).await?;
                let mut recorded = self.app.clone();
                recorded.file_record = Some(empty);
                self.before_manifest = Some(std::mem::replace(&mut self.app, recorded));
                return Ok(());
            }
            Err(e) => return self.refuse(format!("{e:#}")).await,
        };
        if let Some(reason) = self.missing_target(&manifest) {
            return self.refuse(reason).await;
        }
        if let Some(reason) = self.missing_variables(&manifest).await? {
            return self.refuse(reason).await;
        }
        if let Some(reason) = self.missing_toolchain(&manifest).await? {
            return self.refuse(reason).await;
        }
        self.apply_manifest(&manifest, RuntimeOrigin::Manifest)
            .await
    }

    /// A required variable with neither a value nor a default; the deploy stops before anything
    /// is built, since the app could not start.
    async fn missing_variables(&self, manifest: &Manifest) -> anyhow::Result<Option<String>> {
        let Some(required) = &manifest.env else {
            return Ok(None);
        };
        let mut stored = env::keys(&self.ctx.state, &self.app.id).await?;
        stored.extend(env::managed_for(&self.ctx.state, &self.app).await?.keys());
        let missing: Vec<&str> = required
            .iter()
            .filter(|r| !r.optional && r.default.is_none() && !stored.contains(&r.key))
            .map(|r| r.key.as_str())
            .collect();
        if missing.is_empty() {
            return Ok(None);
        }
        let (is, has, it) = if missing.len() == 1 {
            ("is", "has", "it")
        } else {
            ("are", "have", "them")
        };
        Ok(Some(format!(
            "{} {is} required by {TOML_NAME} and {has} no value; set {it} on the Environment tab.",
            missing.join(", ")
        )))
    }

    /// A runtime or version the file names that is not installed; a deploy never downloads one.
    async fn missing_toolchain(&self, manifest: &Manifest) -> anyhow::Result<Option<String>> {
        if manifest.runtime.is_none() && manifest.version.is_none() {
            return Ok(None);
        }
        let kind = manifest.runtime.unwrap_or(self.app.toolchain);
        let Some(version) = manifest
            .version
            .as_deref()
            .or((kind == self.app.toolchain).then_some(self.app.runtime_version.as_str()))
        else {
            return Ok(Some(format!(
                "{TOML_NAME} names the runtime {kind} without a version; add `version`."
            )));
        };
        if kind == self.app.toolchain && version == self.app.runtime_version {
            return Ok(None);
        }
        if toolchain::find(&self.ctx.state, kind, version)
            .await?
            .is_some()
        {
            return Ok(None);
        }
        Ok(Some(missing_manifest_toolchain(kind, version)))
    }

    /// A served domain or a stored path pointing at a process the file no longer names.
    fn missing_target(&self, manifest: &Manifest) -> Option<String> {
        if !manifest.record.processes {
            return None;
        }
        let named = |name: &str| manifest.processes.iter().any(|p| p.name == name);
        for route in &self.app.routes {
            if !named(&route.process)
                && !manifest.routes.iter().any(|r| r.path == route.path)
                && route.path != "/"
            {
                return Some(format!(
                    "The tag has no process named {}, which the path {} points at.",
                    route.process, route.path
                ));
            }
        }
        for d in self.app.served_domains() {
            if !named(&d.target) {
                return Some(format!(
                    "The tag has no process named {}, which {} points at.",
                    d.target, d.domain
                ));
            }
        }
        None
    }

    async fn refuse<T>(&mut self, reason: String) -> anyhow::Result<T> {
        self.refused = true;
        events::emit(
            &self.ctx.state,
            Kind::DeployRefused,
            Some(&self.app.id),
            &self.app.slug,
            &format!("{}: deploy refused. {reason}", self.app.slug),
            Some(&format!("/apps/{}?tab=deploys", self.app.slug)),
        )
        .await;
        bail!("{reason}")
    }

    /// Swap, units, restart, health, lift maintenance; shared by a build and a rollback.
    async fn tail(&mut self, release: Release) -> anyhow::Result<Outcome> {
        self.swap_step(&release).await?;
        if let Err(reason) = self.units_step().await {
            return self.recover(format!("{reason:#}"), &release).await;
        }
        if let Err(reason) = self.restart_step().await {
            return self.recover(format!("{reason:#}"), &release).await;
        }
        if let Some(reason) = self.health_step().await? {
            return self.recover(reason, &release).await;
        }
        self.maintenance_off_step().await?;
        super::finish(
            &self.ctx.state,
            &self.deploy.id,
            Outcome::Live,
            None,
            Some(&release.id),
        )
        .await?;
        self.say(&format!("Live at {}", short(&release.commit_sha)))
            .await?;
        events::emit(
            &self.ctx.state,
            Kind::DeployLive,
            Some(&self.app.id),
            &self.app.slug,
            &format!(
                "{} is live at {} ({}).",
                self.app.slug,
                short(&release.commit_sha),
                release.git_ref
            ),
            Some(&format!("/apps/{}", self.app.slug)),
        )
        .await;
        let protect: Vec<&str> = self.previous.iter().map(|r| r.id.as_str()).collect();
        releases::prune(
            &self.ctx.state,
            self.ctx.platform.as_ref(),
            &self.app,
            releases::KEEP,
            &protect,
        )
        .await?;
        Ok(Outcome::Live)
    }

    pub async fn abort(&mut self, error: anyhow::Error) -> anyhow::Result<Outcome> {
        let reason = format!("{error:#}");
        let _ = self.say(&format!("✗ {reason}")).await;
        self.lift_maintenance().await;
        self.start_stopped().await;
        if let Some(dir) = &self.release_dir
            && !self.swapped
        {
            let _ = self.ctx.platform.remove_tree(dir);
        }
        if let Some(before) = self.before_manifest.take()
            && !self.swapped
            && let Err(e) = self.restore_configuration(&before).await
        {
            let _ = self
                .say(&format!(
                    "The configuration from before this tag could not be restored: {e:#}"
                ))
                .await;
        }
        super::finish(
            &self.ctx.state,
            &self.deploy.id,
            Outcome::Failed,
            Some(&reason),
            None,
        )
        .await?;
        if !self.refused {
            events::emit(
                &self.ctx.state,
                Kind::DeployFailed,
                Some(&self.app.id),
                &self.app.slug,
                &format!("{}: deploy failed. {reason}", self.app.slug),
                Some(&format!("/apps/{}?tab=deploys", self.app.slug)),
            )
            .await;
        }
        Ok(Outcome::Failed)
    }

    /// Labels, roles and filled-in defaults stay; what a running release reads is put back.
    async fn restore_configuration(&mut self, before: &App) -> anyhow::Result<()> {
        self.app = apps::update(
            &self.ctx.state,
            &before.slug,
            apps::AppChanges {
                runtime: Some(before.runtime),
                toolchain: Some(before.toolchain),
                runtime_version: Some(before.runtime_version.clone()),
                commands: Some(before.commands.clone()),
                processes: Some(
                    before
                        .processes
                        .iter()
                        .map(apps::processes::NewProcess::from)
                        .collect(),
                ),
                routes: Some(before.routes.iter().map(apps::NewRoute::from).collect()),
                packages: (!self.packages_installed).then(|| before.packages.clone()),
                file_record: Some(before.file_record.clone()),
                upload_limit: Some(before.upload_limit.clone()),
                ..apps::AppChanges::default()
            },
        )
        .await?;
        write_env(&self.ctx.state, self.ctx.platform.as_ref(), &self.app).await
    }

    async fn start_stopped(&mut self) {
        for unit in self.stopped.drain(..) {
            let _ = self.ctx.platform.service(ServiceAction::Start, &unit);
        }
    }

    async fn clone_step(&mut self) -> anyhow::Result<()> {
        self.enter(DeployState::Cloning).await?;
        let platform = self.ctx.platform.clone();
        let free = platform.disk_free_bytes(&app_dir(&self.app.slug))?;
        if free < DISK_MIN_BYTES {
            bail!(
                "Only {} MB of disk is free and a deploy needs at least {} MB. Free some space and try again.",
                free / (1024 * 1024),
                DISK_MIN_BYTES / (1024 * 1024)
            );
        }
        if !platform.file_exists(Path::new(GIT)) {
            let gate = self.ctx.gate.clone();
            let (_apt, _) = match gate.apt().await {
                Ok(held) => held,
                Err(e) => return self.refuse(e.to_string()).await,
            };
            self.say("Installing git").await?;
            platform
                .install_packages(&["git"])
                .context("installing git")?;
        }
        if self.deploy.commit_sha.is_none() {
            let head = commits::head_of(
                &self.ctx.github,
                &self.ctx.state,
                &self.app,
                Some(&self.deploy.git_ref),
            )
            .await?;
            self.app.repository = head.repository;
            let commit = Commit {
                sha: Some(head.sha),
                message: Some(head.message),
                author: Some(head.author),
            };
            super::set_commit(&self.ctx.state, &self.deploy.id, &commit).await?;
            self.deploy.commit_sha = commit.sha;
            self.deploy.commit_message = commit.message;
            self.deploy.author = commit.author;
        }
        let sha = self.deploy.commit_sha.clone().expect("resolved above");
        let repository = &self.app.repository;
        let token = self
            .ctx
            .github
            .installation_token(&self.ctx.state, crate::github::owner_of(repository))
            .await?;
        let url = format!("https://github.com/{repository}.git");
        let dir = releases::release_dir(&self.app, &sha);
        self.release_dir = Some(dir.clone());
        self.say(&format!("Cloning {repository} at {}", self.deploy.git_ref))
            .await?;
        let clone_ref =
            (!looks_like_sha(&self.deploy.git_ref)).then_some(self.deploy.git_ref.as_str());
        platform.make_dirs(&dir, 0o750)?;
        platform
            .git_clone(&url, clone_ref, &dir, 1, Some(&token))
            .context("cloning the repository")?;
        platform
            .git_checkout(&dir, &sha, Some(&token))
            .with_context(|| format!("checking out {}", short(&sha)))?;
        let head = platform.git_head(&dir)?;
        if head != sha {
            super::set_commit(
                &self.ctx.state,
                &self.deploy.id,
                &Commit {
                    sha: Some(head.clone()),
                    ..Commit::default()
                },
            )
            .await?;
            self.deploy.commit_sha = Some(head.clone());
        }
        let user = user_name(&self.app.slug);
        platform.secure_release(&dir, &user)?;
        self.prepare_caches(&dir, &user)?;
        write_env(&self.ctx.state, platform.as_ref(), &self.app).await?;
        self.say(&format!("Checked out {}", short(&head))).await?;
        Ok(())
    }

    /// Framework caches live under `shared/` and are reached through a link, because the release
    /// is read-only to the running unit.
    fn prepare_caches(&self, dir: &Path, user: &str) -> anyhow::Result<()> {
        let platform = &self.ctx.platform;
        let cache = self.shared().join("cache");
        for name in ["npm", "bun", "pnpm", "yarn", "nuget", "next"] {
            platform.make_dirs_as(user, &cache.join(name), 0o750)?;
        }
        if self.app.toolchain != RuntimeKind::Dotnet {
            let work = work_dir(dir, &self.app.root);
            platform.make_dirs_as(user, &work.join(".next"), 0o755)?;
            platform.symlink_as(user, &cache.join("next"), &work.join(".next/cache"))?;
        }
        Ok(())
    }

    /// Installs what the app lists, which the file has just added to; a deploy never removes.
    async fn packages_step(&mut self) -> anyhow::Result<()> {
        if self.app.packages.is_empty() {
            return self
                .skip(DeployState::InstallingSystemPackages, "no system packages")
                .await;
        }
        let missing = packages::missing(self.ctx.platform.as_ref(), &self.app.packages)
            .context("checking system packages")?;
        if missing.is_empty() {
            return self
                .skip(
                    DeployState::InstallingSystemPackages,
                    &format!("all {} packages already present", self.app.packages.len()),
                )
                .await;
        }
        self.enter(DeployState::InstallingSystemPackages).await?;
        if let Err(e) = self.ctx.gate.known() {
            return self.refuse(e.to_string()).await;
        }
        let resolved: Vec<String> = missing
            .iter()
            .flat_map(|p| self.ctx.platform.resolve_package(p))
            .collect();
        self.say(&format!("Installing {}", resolved.join(", ")))
            .await?;
        let preexisting = match packages::install(
            self.ctx.platform.as_ref(),
            &self.ctx.gate,
            &self.app.packages,
        )
        .await
        {
            Ok(preexisting) => preexisting,
            Err(e) if e.downcast_ref::<ReleaseError>().is_some() => {
                return self.refuse(e.to_string()).await;
            }
            Err(e) => return Err(e).context("installing system packages"),
        };
        self.packages_installed = true;
        packages::record(&self.ctx.state, &self.app.packages, &preexisting).await?;
        let count = missing.len();
        let note = if count == 1 {
            "1 package".to_string()
        } else {
            format!("{count} packages")
        };
        super::note(
            &self.ctx.state,
            &self.deploy.id,
            DeployState::InstallingSystemPackages,
            &note,
        )
        .await
    }

    async fn command_step(&mut self, state: DeployState, what: &str) -> anyhow::Result<()> {
        let command = match what {
            "install" => self.app.commands.install.clone(),
            _ => self.app.commands.build.clone(),
        };
        let Some(command) = command.filter(|c| !c.trim().is_empty()) else {
            return self.skip(state, &format!("no {what} command")).await;
        };
        self.enter(state).await?;
        self.run_command(what, Phase::Build, &command, self.ctx.build_timeout)
            .await
    }

    async fn migration_steps(&mut self) -> anyhow::Result<()> {
        let Some(migrate) = self
            .app
            .commands
            .migrate
            .clone()
            .filter(|c| !c.trim().is_empty())
        else {
            for state in [
                DeployState::Snapshotting,
                DeployState::MaintenanceOn,
                DeployState::Migrating,
            ] {
                self.skip(state, "no migration command").await?;
            }
            return Ok(());
        };
        let linked = postgres::linked_to(&self.ctx.state, &self.app.id).await?;
        if linked.is_empty() {
            self.skip(DeployState::Snapshotting, "no linked database")
                .await?;
        } else {
            self.enter(DeployState::Snapshotting).await?;
            let taken = snapshots::take(
                &self.ctx.state,
                self.ctx.platform.as_ref(),
                &self.app,
                &self.deploy.id,
            )
            .await
            .context("taking the pre-migration snapshot")?;
            for snapshot in &taken {
                self.say(&format!(
                    "Snapshot of {} at {}",
                    snapshot.database, snapshot.path
                ))
                .await?;
            }
            super::note(
                &self.ctx.state,
                &self.deploy.id,
                DeployState::Snapshotting,
                &format!("{} database(s)", taken.len()),
            )
            .await?;
        }
        self.maintenance_on_step().await?;
        self.enter(DeployState::Migrating).await?;
        self.run_command("migration", Phase::Run, &migrate, self.ctx.migrate_timeout)
            .await
    }

    async fn maintenance_on_step(&mut self) -> anyhow::Result<()> {
        if !self.app.pause_for_migrations {
            return self
                .skip(DeployState::MaintenanceOn, "traffic kept flowing")
                .await;
        }
        self.enter(DeployState::MaintenanceOn).await?;
        maintenance::on(self.ctx.platform.as_ref(), &self.app.slug)?;
        self.maintenance_on = true;
        if self.app.current_release_id.is_some() {
            for unit in self.running.clone() {
                let file = Path::new(SYSTEMD_UNIT_DIR).join(format!("{unit}.service"));
                if !self.ctx.platform.file_exists(&file) {
                    continue;
                }
                self.ctx
                    .platform
                    .service(ServiceAction::Stop, &unit)
                    .with_context(|| format!("stopping {unit}"))?;
                self.stopped.push(unit);
            }
            self.say("Every process is stopped until the migration is through")
                .await?;
        }
        Ok(())
    }

    async fn swap_step(&mut self, release: &Release) -> anyhow::Result<()> {
        self.enter(DeployState::Swapping).await?;
        self.previous = match &self.app.current_release_id {
            Some(id) => releases::by_id(&self.ctx.state, id).await?,
            None => None,
        };
        self.ctx
            .platform
            .symlink_swap(Path::new(&release.dir), &releases::current_link(&self.app))?;
        releases::set_current(&self.ctx.state, &self.app.id, Some(&release.id)).await?;
        self.swapped = true;
        Ok(())
    }

    /// Every process gets its unit for this release, and the site follows the paths.
    async fn units_step(&mut self) -> anyhow::Result<()> {
        provision::write_units(&self.ctx.state, self.ctx.platform.as_ref(), &self.app)
            .await
            .context("writing the units")?;
        provision::refresh_vhost(self.ctx.platform.as_ref(), &self.app)?;
        Ok(())
    }

    async fn restart_step(&mut self) -> anyhow::Result<()> {
        let units: Vec<(String, String)> = self
            .app
            .command_processes()
            .map(|p| (p.name.clone(), p.unit_name(&self.app.slug)))
            .collect();
        if units.is_empty() {
            return self
                .skip(DeployState::Restarting, "folders only, nothing to restart")
                .await;
        }
        self.enter(DeployState::Restarting).await?;
        for (name, unit) in units {
            let action = if self.ctx.platform.service_is_active(&unit) {
                ServiceAction::Restart
            } else {
                ServiceAction::EnableNow
            };
            self.ctx
                .platform
                .service(action, &unit)
                .with_context(|| format!("starting {name}"))?;
        }
        self.stopped.clear();
        Ok(())
    }

    /// `None` when every process is healthy; otherwise the sentence for the deploy. A port
    /// process answers its health path within the budget; a worker is still running after
    /// the settle time.
    async fn health_step(&mut self) -> anyhow::Result<Option<String>> {
        let processes: Vec<_> = self.app.command_processes().cloned().collect();
        if processes.is_empty() {
            self.skip(
                DeployState::HealthChecking,
                "folders only, nothing to check",
            )
            .await?;
            return Ok(None);
        }
        self.enter(DeployState::HealthChecking).await?;
        let budget = Duration::from_secs(self.app.startup_budget_secs as u64);
        for process in &processes {
            let Some(port) = process.port else {
                continue;
            };
            let path = process.health_path.clone().unwrap_or_else(|| "/".into());
            let url = format!("http://127.0.0.1:{port}{path}");
            let started = Instant::now();
            loop {
                let answer = self
                    .ctx
                    .probe
                    .get(&url)
                    .timeout(HEALTH_TIMEOUT)
                    .send()
                    .await;
                if let Ok(res) = answer
                    && (res.status().is_success() || res.status().is_redirection())
                {
                    self.say(&format!(
                        "{} healthy after {}s ({path} answered {})",
                        process.name,
                        started.elapsed().as_secs(),
                        res.status().as_u16()
                    ))
                    .await?;
                    break;
                }
                if started.elapsed() >= budget {
                    return Ok(Some(format!(
                        "The health check at {path} for {} did not pass within {}s.",
                        process.name, self.app.startup_budget_secs
                    )));
                }
                tokio::time::sleep(self.ctx.health_interval).await;
            }
        }
        let workers: Vec<_> = processes.iter().filter(|p| p.port.is_none()).collect();
        if !workers.is_empty() {
            tokio::time::sleep(self.ctx.settle).await;
            for process in workers {
                let unit = process.unit_name(&self.app.slug);
                if !self.ctx.platform.service_is_active(&unit) {
                    return Ok(Some(format!(
                        "The process {} stopped within {}s of starting.",
                        process.name,
                        self.ctx.settle.as_secs()
                    )));
                }
                self.say(&format!(
                    "{} still running after {}s",
                    process.name,
                    self.ctx.settle.as_secs()
                ))
                .await?;
            }
        }
        Ok(None)
    }

    /// The previous release is present and built, so repointing, rewriting the units for
    /// what that release describes, and restarting is enough.
    async fn recover(&mut self, reason: String, attempted: &Release) -> anyhow::Result<Outcome> {
        self.say(&format!("✗ {reason}")).await?;
        let previous = self
            .previous
            .clone()
            .filter(|p| releases::on_disk(self.ctx.platform.as_ref(), Path::new(&p.dir)));
        let (outcome, reason) = match previous {
            Some(previous) => {
                self.ctx
                    .platform
                    .symlink_swap(Path::new(&previous.dir), &releases::current_link(&self.app))?;
                releases::set_current(&self.ctx.state, &self.app.id, Some(&previous.id)).await?;
                if let Some(before) = self.before_manifest.take()
                    && let Err(e) = self.restore_configuration(&before).await
                {
                    self.say(&format!(
                        "The configuration from before this tag could not be restored: {e:#}"
                    ))
                    .await?;
                }
                let _ =
                    provision::write_units(&self.ctx.state, self.ctx.platform.as_ref(), &self.app)
                        .await;
                let _ = provision::refresh_vhost(self.ctx.platform.as_ref(), &self.app);
                for process in self.app.command_processes() {
                    let unit = process.unit_name(&self.app.slug);
                    let action = if self.ctx.platform.service_is_active(&unit) {
                        ServiceAction::Restart
                    } else {
                        ServiceAction::EnableNow
                    };
                    self.ctx.platform.service(action, &unit)?;
                }
                self.stopped.clear();
                self.say(&format!("Rolled back to {}", short(&previous.commit_sha)))
                    .await?;
                (
                    Outcome::RolledBack,
                    format!("{reason} Rolled back to {}.", short(&previous.commit_sha)),
                )
            }
            None => {
                for process in self.app.command_processes() {
                    let _ = self
                        .ctx
                        .platform
                        .service(ServiceAction::Stop, &process.unit_name(&self.app.slug));
                }
                self.stopped.clear();
                releases::set_current(&self.ctx.state, &self.app.id, None).await?;
                self.say("No earlier release to fall back to; every process is stopped")
                    .await?;
                (Outcome::Failed, reason)
            }
        };
        self.lift_maintenance().await;
        super::finish(
            &self.ctx.state,
            &self.deploy.id,
            outcome,
            Some(&reason),
            Some(&attempted.id),
        )
        .await?;
        events::emit(
            &self.ctx.state,
            Kind::DeployFailed,
            Some(&self.app.id),
            &self.app.slug,
            &format!("{}: deploy failed. {reason}", self.app.slug),
            Some(&format!("/apps/{}?tab=deploys", self.app.slug)),
        )
        .await;
        Ok(outcome)
    }

    async fn maintenance_off_step(&mut self) -> anyhow::Result<()> {
        if !self.maintenance_on {
            let note = if self
                .app
                .commands
                .migrate
                .as_deref()
                .unwrap_or("")
                .trim()
                .is_empty()
                && self.deploy.trigger != Trigger::Rollback
            {
                "no migration command"
            } else {
                "traffic was not paused"
            };
            return self.skip(DeployState::MaintenanceOff, note).await;
        }
        self.enter(DeployState::MaintenanceOff).await?;
        maintenance::off(self.ctx.platform.as_ref(), &self.app.slug)?;
        self.maintenance_on = false;
        Ok(())
    }

    async fn lift_maintenance(&mut self) {
        if self.maintenance_on {
            let _ = maintenance::off(self.ctx.platform.as_ref(), &self.app.slug);
            self.maintenance_on = false;
        }
    }

    async fn run_command(
        &self,
        what: &str,
        phase: Phase,
        command: &str,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let dir = self.release_dir.clone().expect("cloned before any command");
        let spec = RunSpec {
            unit: format!("ferrum-build-{}-{}", self.app.slug, short(&self.deploy.id)),
            user: user_name(&self.app.slug),
            cwd: work_dir(&dir, &self.app.root),
            command: command.to_string(),
            env: self.command_env(phase).await?,
            memory_max_mb: self.ctx.build_memory_mb,
            cpu_weight: CPU_WEIGHT,
            io_weight: IO_WEIGHT,
            timeout,
        };
        self.say(&format!("$ {command}")).await?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Stream, String)>();
        let platform = self.ctx.platform.clone();
        let spawned = spec.clone();
        let handle = tokio::task::spawn_blocking(move || {
            platform.run_scoped(&spawned, &mut |stream, line| {
                let _ = tx.send((stream, line.to_string()));
            })
        });
        let mut last_stderr = None;
        let mut last = None;
        let mut tail: Vec<String> = Vec::new();
        while let Some((stream, line)) = rx.recv().await {
            let name = match stream {
                Stream::Stdout => "stdout",
                Stream::Stderr => "stderr",
            };
            log::append(&self.ctx.state, &self.ctx.log, &self.deploy.id, name, &line).await?;
            if !line.trim().is_empty() {
                if stream == Stream::Stderr {
                    last_stderr = Some(line.clone());
                }
                if tail.len() == FAILURE_TAIL {
                    tail.remove(0);
                }
                tail.push(line.clone());
                last = Some(line);
            }
        }
        let exit = handle.await??;
        if let Exit::Code(code) = exit
            && code != 0
        {
            let keys = env_scan::keys_in_failure(&tail);
            if !keys.is_empty() {
                for key in &keys {
                    env::note_named_by_failure(&self.ctx.state, &self.app.id, key, what).await?;
                }
                bail!(env_scan::failure_sentence(what, &keys));
            }
        }
        let sentence = exit_sentence(what, &exit, self.ctx.build_memory_mb, timeout);
        match (exit, sentence) {
            (_, None) => Ok(()),
            (Exit::Code(_), Some(sentence)) => {
                let tail = last_stderr
                    .or(last)
                    .map(|l| format!(": {l}"))
                    .unwrap_or_default();
                bail!("{sentence}{tail}")
            }
            (_, Some(sentence)) => bail!("{sentence}"),
        }
    }

    async fn command_env(&self, phase: Phase) -> anyhow::Result<Vec<(String, String)>> {
        command_env(&self.ctx, &self.app, phase).await
    }

    fn shared(&self) -> PathBuf {
        app_dir(&self.app.slug).join("shared")
    }

    async fn say(&self, text: &str) -> anyhow::Result<()> {
        log::append(
            &self.ctx.state,
            &self.ctx.log,
            &self.deploy.id,
            SYSTEM,
            text,
        )
        .await?;
        Ok(())
    }

    async fn enter(&self, state: DeployState) -> anyhow::Result<()> {
        super::enter(&self.ctx.state, &self.deploy.id, state).await?;
        self.say(&format!("→ {}", state.as_str())).await
    }

    async fn skip(&self, state: DeployState, note: &str) -> anyhow::Result<()> {
        super::skip(&self.ctx.state, &self.deploy.id, state, note).await
    }
}

/// The same content as the env file, so a command sees what the unit will, plus the
/// toolchain, a writable home and the caches.
pub async fn command_env(
    ctx: &Ctx,
    app: &App,
    phase: Phase,
) -> anyhow::Result<Vec<(String, String)>> {
    let kind = match phase {
        Phase::Build => app.toolchain,
        Phase::Run => app.runtime,
    };
    let toolchain_dir = ctx.toolchains.dir(app.toolchain, &app.runtime_version);
    let mut env = rt::by_kind(kind).env_for(phase, &toolchain_dir, app.main_port());
    if let Some(port) = app.main_port() {
        env.push(("PORT".into(), port.to_string()));
    }
    if let Some(extra) = toolchain::extra_for(&ctx.state, &ctx.toolchains, app).await?
        && let Some(path) = env.iter_mut().find(|(k, _)| k == "PATH")
    {
        path.1 = toolchain::path_with_extra(&path.1, &extra, app.toolchain);
    }
    let shared = app_dir(&app.slug).join("shared");
    let user = user_name(&app.slug);
    env.push(("HOME".into(), shared.to_string_lossy().into()));
    env.push(("USER".into(), user.clone()));
    env.push(("LOGNAME".into(), user));
    env.push(("LANG".into(), "C.UTF-8".into()));
    for (key, dir) in [
        ("npm_config_cache", "npm"),
        ("BUN_INSTALL_CACHE_DIR", "bun"),
        ("npm_config_store_dir", "pnpm"),
        ("YARN_CACHE_FOLDER", "yarn"),
        ("NUGET_PACKAGES", "nuget"),
        ("COREPACK_HOME", "corepack"),
    ] {
        env.push((
            key.into(),
            shared.join("cache").join(dir).to_string_lossy().into(),
        ));
    }
    let vars = env::all(&ctx.state, &app.id).await?;
    let managed = env::managed_for(&ctx.state, app).await?;
    env.extend(env::pairs(&vars, &managed, &app.ports(), app.runtime));
    Ok(dedup_last(env))
}

/// One deploy log line for what the file changed.
fn describe_manifest(manifest: &Manifest, applied: &App) -> String {
    let file = TOML_NAME;
    let mut tail = String::new();
    if let Some(packages) = &manifest.packages {
        tail.push_str(&format!("; {} packages", packages.len()));
    }
    if let Some(required) = &manifest.env {
        let optional = required.iter().filter(|r| r.optional).count();
        tail.push_str(&format!(
            "; {} variables required",
            required.len() - optional
        ));
        if optional > 0 {
            tail.push_str(&format!(", {optional} optional"));
        }
    }
    if let Some(limit) = &manifest.upload_limit {
        tail.push_str(&format!("; uploads up to {}", limit.display()));
    }
    if !manifest.record.processes && manifest.record.start.is_none() {
        return format!("{file} read; it names no processes, so the list stays as it is{tail}");
    }
    let processes: Vec<String> = applied
        .processes
        .iter()
        .map(|p| match (p.port, p.static_dir()) {
            (Some(port), _) => format!("{} (port {port})", p.name),
            (None, Some(_)) => format!("{} (folder)", p.name),
            (None, None) => p.name.clone(),
        })
        .collect();
    let paths: Vec<String> = applied
        .routes
        .iter()
        .map(|r| format!("{} → {}", r.path, r.process))
        .collect();
    format!(
        "{file}: processes {}; paths {}{tail}",
        processes.join(", "),
        paths.join(", ")
    )
}

struct RollbackRuntime {
    kind: RuntimeKind,
    version: String,
    from_manifest: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeOrigin<'a> {
    Manifest,
    ManifestAt(&'a str),
    Release(&'a str),
}

fn missing_manifest_toolchain(kind: RuntimeKind, version: &str) -> String {
    format!(
        "{TOML_NAME} asks for {} {version}, which is not installed. Install it from System → Runtimes, then deploy again.",
        kind.label()
    )
}

/// `None` when the runtime did not change.
fn runtime_line(
    before: (RuntimeKind, &str),
    after: (RuntimeKind, &str),
    origin: RuntimeOrigin<'_>,
) -> Option<String> {
    if before == after {
        return None;
    }
    let new = if before.0 == after.0 {
        after.1.to_string()
    } else {
        format!("{} {}", after.0.label(), after.1)
    };
    let from = match origin {
        RuntimeOrigin::Manifest => format!("from {TOML_NAME}"),
        RuntimeOrigin::ManifestAt(tag) => format!("from {TOML_NAME} at {tag}"),
        RuntimeOrigin::Release(tag) => format!("from release {tag}"),
    };
    Some(format!(
        "Runtime: {} {} → {new}, {from}",
        before.0.label(),
        before.1
    ))
}

/// A sentence for an exit that is not success, or `None` for status 0.
pub fn exit_sentence(what: &str, exit: &Exit, memory_mb: u64, timeout: Duration) -> Option<String> {
    Some(match exit {
        Exit::Code(0) => return None,
        Exit::Killed { signal: 9 } | Exit::Code(137) => format!(
            "The {what} exceeded {memory_mb} MB and was stopped. Raise the build limit or reduce peak memory."
        ),
        Exit::TimedOut => format!(
            "The {what} did not finish within {} minutes.",
            timeout.as_secs() / 60
        ),
        Exit::Killed { signal } => format!("The {what} was killed by signal {signal}."),
        Exit::Code(code) => format!("The {what} exited with status {code}"),
    })
}

pub fn work_dir(release: &Path, root: &str) -> PathBuf {
    if root.trim().is_empty() {
        release.to_path_buf()
    } else {
        release.join(root.trim_matches('/'))
    }
}

pub fn looks_like_sha(git_ref: &str) -> bool {
    git_ref.len() >= 7 && git_ref.chars().all(|c| c.is_ascii_hexdigit())
}

fn dedup_last(env: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::with_capacity(env.len());
    for (key, value) in env {
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some(existing) => existing.1 = value,
            None => out.push((key, value)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_root_directory_nests_the_work_dir_and_a_sha_is_told_from_a_branch() {
        assert_eq!(work_dir(Path::new("/r"), ""), Path::new("/r"));
        assert_eq!(
            work_dir(Path::new("/r"), "apps/web/"),
            Path::new("/r/apps/web")
        );
        assert!(looks_like_sha("a3f9c2d4e81b06f5c9a2"));
        assert!(!looks_like_sha("main"));
        assert!(!looks_like_sha("release"));
        assert!(!looks_like_sha("abc"));
        assert!(looks_like_sha("deadbee"));
    }

    #[test]
    fn the_runtime_line_names_a_changed_version_or_kind_and_nothing_else() {
        assert_eq!(
            runtime_line(
                (RuntimeKind::Bun, "1.4.4"),
                (RuntimeKind::Bun, "1.4.2"),
                RuntimeOrigin::Manifest,
            )
            .as_deref(),
            Some("Runtime: Bun 1.4.4 → 1.4.2, from ferrum.toml")
        );
        assert_eq!(
            runtime_line(
                (RuntimeKind::Node, "22.11.0"),
                (RuntimeKind::Bun, "1.4.5"),
                RuntimeOrigin::Manifest,
            )
            .as_deref(),
            Some("Runtime: Node 22.11.0 → Bun 1.4.5, from ferrum.toml")
        );
        assert_eq!(
            runtime_line(
                (RuntimeKind::Bun, "1.4.5"),
                (RuntimeKind::Bun, "1.4.4"),
                RuntimeOrigin::ManifestAt("0.3.2"),
            )
            .as_deref(),
            Some("Runtime: Bun 1.4.5 → 1.4.4, from ferrum.toml at 0.3.2")
        );
        assert_eq!(
            runtime_line(
                (RuntimeKind::Bun, "1.4.5"),
                (RuntimeKind::Bun, "1.4.4"),
                RuntimeOrigin::Release("0.3.2"),
            )
            .as_deref(),
            Some("Runtime: Bun 1.4.5 → 1.4.4, from release 0.3.2")
        );
        assert_eq!(
            runtime_line(
                (RuntimeKind::Bun, "1.4.5"),
                (RuntimeKind::Bun, "1.4.5"),
                RuntimeOrigin::Manifest,
            ),
            None
        );
    }

    #[test]
    fn the_ferrum_toml_line_names_the_upload_limit_only_when_the_file_sets_it() {
        let app = crate::apps::tests::app("ledger");
        let line = |text: &str| {
            let m = manifest::from_toml(&manifest::parse_toml(text).unwrap()).unwrap();
            describe_manifest(&m, &app)
        };
        let set = line("upload_limit = \"600M\"\n");
        assert!(set.ends_with("; uploads up to 600 MB"), "{set}");
        let with_processes =
            line("upload_limit = \"2G\"\n[processes.web]\nstart = \"bun run start\"\n");
        assert!(
            with_processes.ends_with("; uploads up to 2 GB"),
            "{with_processes}"
        );
        let silent = line("build = \"bun run build\"\n");
        assert!(!silent.contains("uploads"), "{silent}");
    }

    #[test]
    fn later_keys_win() {
        let env = dedup_last(vec![
            ("PATH".into(), "a".into()),
            ("X".into(), "1".into()),
            ("PATH".into(), "b".into()),
        ]);
        assert_eq!(
            env,
            vec![("PATH".into(), "b".into()), ("X".into(), "1".into())]
        );
    }
}
