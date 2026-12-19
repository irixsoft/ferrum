use super::{ArchiveFormat, Mirrors, Runtime, RuntimeKind, Source, Target, by_kind, node};
use crate::apps::{self, App, unit::unit_path};
use crate::release::Gate;
use crate::state::State;
use crate::{deploy, time};
use anyhow::{Context, bail};
use ferrum_platform::Platform;
use serde::Serialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::OwnedMutexGuard;

pub const RUNTIMES_DIR: &str = "/var/lib/ferrum/runtimes";
const SCRIPT_NAME: &str = "install.sh";

type Version = (RuntimeKind, String);

static LOCKS: LazyLock<Mutex<HashMap<Version, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);
static INSTALLING: LazyLock<Mutex<HashSet<Version>>> = LazyLock::new(Default::default);

/// One lock per kind and version, held by an install from download until its record is written.
pub async fn lock(kind: RuntimeKind, version: &str) -> OwnedMutexGuard<()> {
    let lock = LOCKS
        .lock()
        .expect("toolchain locks")
        .entry((kind, version.to_string()))
        .or_default()
        .clone();
    lock.lock_owned().await
}

/// The versions an install is working on right now; holding `lock` alone does not count.
pub fn installing() -> Vec<Version> {
    INSTALLING
        .lock()
        .expect("toolchains installing")
        .iter()
        .cloned()
        .collect()
}

pub async fn present(
    state: &State,
    store: &Store,
    runtime: &dyn Runtime,
    version: &str,
) -> anyhow::Result<bool> {
    Ok(find(state, runtime.kind(), version).await?.is_some()
        && store
            .dir(runtime.kind(), version)
            .join(runtime.binary())
            .exists())
}

struct Installing(Version);

impl Installing {
    fn start(kind: RuntimeKind, version: &str) -> Self {
        let key = (kind, version.to_string());
        INSTALLING
            .lock()
            .expect("toolchains installing")
            .insert(key.clone());
        Self(key)
    }
}

impl Drop for Installing {
    fn drop(&mut self) {
        if let Ok(mut set) = INSTALLING.lock() {
            set.remove(&self.0);
        }
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Default for Store {
    fn default() -> Self {
        Self::at(RUNTIMES_DIR)
    }
}

impl Store {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn dir(&self, kind: RuntimeKind, version: &str) -> PathBuf {
        self.root.join(kind.as_str()).join(version)
    }

    fn partial(&self, kind: RuntimeKind, version: &str) -> PathBuf {
        self.root
            .join(kind.as_str())
            .join(format!("{version}.partial"))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Toolchain {
    pub kind: RuntimeKind,
    pub version: String,
    pub path: String,
    pub size_bytes: i64,
    pub installed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Progress {
    Downloading { received: u64, total: Option<u64> },
    Extracting,
    Installing,
    Ready,
    Failed { error: String },
}

pub async fn installed(state: &State) -> anyhow::Result<Vec<Toolchain>> {
    let rows = sqlx::query!(
        r#"SELECT kind AS "kind!: RuntimeKind", version AS "version!", path AS "path!",
                  size_bytes AS "size_bytes!", installed_at AS "installed_at!"
           FROM toolchains ORDER BY kind, version"#
    )
    .fetch_all(&state.pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Toolchain {
            kind: r.kind,
            version: r.version,
            path: r.path,
            size_bytes: r.size_bytes,
            installed_at: time::utc(r.installed_at),
        })
        .collect())
}

pub async fn find(
    state: &State,
    kind: RuntimeKind,
    version: &str,
) -> anyhow::Result<Option<Toolchain>> {
    Ok(installed(state)
        .await?
        .into_iter()
        .find(|t| t.kind == kind && t.version == version))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InUse {
    Apps(Vec<String>),
    OnPath { app: String, command: String },
    DeployRunning,
    Installing { runtime: String, version: String },
}

impl fmt::Display for InUse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Apps(apps) => write!(f, "In use by {}", apps.join(", ")),
            Self::OnPath { app, command } => write!(f, "On PATH for {app}'s {command} commands"),
            Self::DeployRunning => f.write_str("A deploy is running"),
            Self::Installing { runtime, version } => write!(f, "{runtime} {version} is installing"),
        }
    }
}

/// Why the version cannot be removed now; units count with the version Ferrum last wrote into them.
pub async fn in_use(
    state: &State,
    platform: &dyn Platform,
    kind: RuntimeKind,
    version: &str,
) -> anyhow::Result<Vec<InUse>> {
    let dir = Store::default().dir(kind, version);
    let mut using = BTreeSet::new();
    let mut on_path = BTreeSet::new();
    for app in apps::list(state).await? {
        if app.toolchain == kind && app.runtime_version == version {
            using.insert(app.slug.clone());
        }
        for process in app.command_processes() {
            let unit = platform.read_file(&unit_path(&app.slug, &process.name))?;
            if !unit.is_some_and(|u| names_dir(&u, &dir)) {
                continue;
            }
            if app.toolchain == kind {
                using.insert(app.slug.clone());
            } else {
                on_path.insert(app.slug.clone());
            }
        }
    }

    let mut reasons = Vec::new();
    if !using.is_empty() {
        reasons.push(InUse::Apps(using.into_iter().collect()));
    }
    reasons.extend(on_path.into_iter().map(|app| InUse::OnPath {
        app,
        command: kind.as_str().to_string(),
    }));
    if deploy::running(state).await?.is_some() {
        reasons.push(InUse::DeployRunning);
    }
    let mut installs = installing();
    installs.sort_by_key(|(kind, version)| (kind.as_str(), version.clone()));
    reasons.extend(
        installs
            .into_iter()
            .map(|(kind, version)| InUse::Installing {
                runtime: kind.label().to_string(),
                version,
            }),
    );
    Ok(reasons)
}

fn names_dir(unit: &str, dir: &Path) -> bool {
    let dir = dir.to_string_lossy();
    unit.match_indices(dir.as_ref()).any(|(at, _)| {
        unit[at + dir.len()..]
            .chars()
            .next()
            .is_none_or(|c| matches!(c, '/' | ':' | '\n' | ' ' | '"' | '\''))
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Removal {
    Removed,
    NotInstalled,
    InUse(Vec<InUse>),
}

/// Under the version's lock; packages installed beside a runtime, such as .NET's ICU, stay.
pub async fn remove(
    state: &State,
    platform: &dyn Platform,
    store: &Store,
    kind: RuntimeKind,
    version: &str,
) -> anyhow::Result<Removal> {
    if !by_kind(kind).valid_version(version) {
        return Ok(Removal::NotInstalled);
    }
    let _held = lock(kind, version).await;
    if find(state, kind, version).await?.is_none() {
        return Ok(Removal::NotInstalled);
    }
    let reasons = in_use(state, platform, kind, version).await?;
    if !reasons.is_empty() {
        return Ok(Removal::InUse(reasons));
    }
    platform.remove_tree(&store.dir(kind, version))?;
    sqlx::query!(
        "DELETE FROM toolchains WHERE kind = ? AND version = ?",
        kind,
        version
    )
    .execute(&state.pool)
    .await?;
    Ok(Removal::Removed)
}

/// Adds `extra` to a PATH that starts with the app's own toolchain. Node's directory always
/// comes before Bun's, whose `node` is Bun itself.
pub fn path_with_extra(path: &str, extra: &Path, own: RuntimeKind) -> String {
    let extra = extra.display();
    match (own, path.split_once(':')) {
        (RuntimeKind::Bun, _) | (_, None) => format!("{extra}:{path}"),
        (_, Some((first, rest))) => format!("{first}:{extra}:{rest}"),
    }
}

fn first_words(app: &App) -> impl Iterator<Item = &str> {
    [&app.commands.install, &app.commands.build]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .chain(app.processes.iter().filter_map(|p| p.start()))
        .filter_map(|c| c.split_whitespace().next())
}

/// Whether the app's commands run `pnpm` or `yarn`, which a Node toolchain reaches through corepack.
pub fn uses_corepack(app: &App) -> bool {
    first_words(app).any(|w| matches!(w, "pnpm" | "pnpx" | "yarn" | "corepack"))
}

/// The newest installed toolchain of the other tool an app's commands start with: Bun beside
/// Node when a command starts with `bun`, and the reverse. Never installs one.
pub async fn extra_for(state: &State, store: &Store, app: &App) -> anyhow::Result<Option<PathBuf>> {
    let wanted = first_words(app)
        .filter_map(|w| match w {
            "bun" | "bunx" => Some(RuntimeKind::Bun),
            "npm" | "npx" | "pnpm" | "yarn" | "node" | "corepack" => Some(RuntimeKind::Node),
            _ => None,
        })
        .find(|k| *k != app.toolchain);
    let Some(kind) = wanted else {
        return Ok(None);
    };
    let mut found: Vec<_> = installed(state)
        .await?
        .into_iter()
        .filter(|t| t.kind == kind)
        .collect();
    found.sort_by_key(|t| version_key(&t.version));
    Ok(found.last().map(|t| bin_dir(store, kind, &t.version)))
}

pub fn bin_dir(store: &Store, kind: RuntimeKind, version: &str) -> PathBuf {
    let dir = store.dir(kind, version);
    dir.join(by_kind(kind).binary())
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or(dir)
}

fn version_key(version: &str) -> Vec<u64> {
    version.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

async fn record(
    state: &State,
    kind: RuntimeKind,
    version: &str,
    path: &Path,
    size: i64,
) -> anyhow::Result<()> {
    let path = path.to_string_lossy();
    sqlx::query!(
        "INSERT INTO toolchains (kind, version, path, size_bytes, installed_at)
         VALUES (?, ?, ?, ?, datetime('now'))
         ON CONFLICT(kind, version) DO UPDATE SET
           path = excluded.path, size_bytes = excluded.size_bytes, installed_at = excluded.installed_at",
        kind,
        version,
        path,
        size
    )
    .execute(&state.pool)
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn ensure(
    state: &State,
    platform: &dyn Platform,
    http: &reqwest::Client,
    store: &Store,
    gate: &Gate,
    runtime: &dyn Runtime,
    version: &str,
    target: Target,
    mirrors: &Mirrors,
    mut progress: impl FnMut(Progress),
) -> anyhow::Result<PathBuf> {
    let kind = runtime.kind();
    if !runtime.valid_version(version) {
        bail!("{version} is not a version {kind} can install");
    }
    let _held = lock(kind, version).await;
    let dir = store.dir(kind, version);
    if present(state, store, runtime, version).await? {
        let _installing = Installing::start(kind, version);
        complete(platform, http, runtime, &dir, mirrors, &mut progress).await?;
        progress(Progress::Ready);
        return Ok(dir);
    }
    let (_apt, _) = gate.apt().await?;
    let _installing = Installing::start(kind, version);

    let partial = store.partial(kind, version);
    let source = runtime
        .source(version, target, &partial, mirrors)
        .with_context(|| format!("{kind} has no toolchain of its own"))?;

    remove_if_present(&partial)?;
    std::fs::create_dir_all(&partial)?;

    let outcome = install(platform, http, &source, &partial, &mut progress).await;
    if let Err(e) = outcome {
        remove_if_present(&partial)?;
        return Err(e);
    }

    let binary = partial.join(runtime.binary());
    if !binary.exists() {
        remove_if_present(&partial)?;
        bail!(
            "the {kind} {version} toolchain did not produce {}",
            runtime.binary()
        );
    }

    if let Err(e) = complete(platform, http, runtime, &partial, mirrors, &mut progress).await {
        remove_if_present(&partial)?;
        return Err(e);
    }
    remove_if_present(&dir)?;
    std::fs::rename(&partial, &dir)
        .with_context(|| format!("moving {} into place", dir.display()))?;
    let size = size_of(&dir)?;
    record(state, kind, version, &dir, size as i64).await?;
    progress(Progress::Ready);
    Ok(dir)
}

async fn install(
    platform: &dyn Platform,
    http: &reqwest::Client,
    source: &Source,
    partial: &Path,
    progress: &mut impl FnMut(Progress),
) -> anyhow::Result<()> {
    match source {
        Source::Archive {
            url,
            format,
            strip_components,
        } => {
            let bytes = download(http, url, progress).await?;
            progress(Progress::Extracting);
            match format {
                ArchiveFormat::TarGz => platform.extract_tar_gz(&bytes, partial, *strip_components),
                ArchiveFormat::Zip => platform.extract_zip(&bytes, partial, *strip_components),
            }
            .with_context(|| format!("unpacking {url}"))?;
        }
        Source::Script {
            url,
            args,
            packages,
        } => {
            let script = download(http, url, progress).await?;
            let text = String::from_utf8(script).context("the installer is not text")?;
            let script_path = partial.join(SCRIPT_NAME);
            platform.write_file(&script_path, &text, 0o755)?;

            let resolved: Vec<String> = packages
                .iter()
                .flat_map(|p| platform.resolve_package(p))
                .collect();
            let names: Vec<&str> = resolved.iter().map(String::as_str).collect();
            progress(Progress::Installing);
            platform
                .install_packages(&names)
                .context("installing the packages the runtime needs")?;

            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            platform
                .run_installer(&script_path, &args, &[])
                .with_context(|| format!("running {url}"))?;
            platform.remove_file(&script_path)?;
        }
    }
    Ok(())
}

async fn download(
    http: &reqwest::Client,
    url: &str,
    progress: &mut impl FnMut(Progress),
) -> anyhow::Result<Vec<u8>> {
    let mut res = http
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .with_context(|| format!("downloading {url}"))?;
    let total = res.content_length();
    let mut bytes = Vec::with_capacity(total.unwrap_or(0) as usize);
    progress(Progress::Downloading { received: 0, total });
    while let Some(chunk) = res.chunk().await? {
        bytes.extend_from_slice(&chunk);
        progress(Progress::Downloading {
            received: bytes.len() as u64,
            total,
        });
    }
    Ok(bytes)
}

/// Adds what an installed toolchain is missing, corepack for a Node without one, then its links.
pub async fn complete(
    platform: &dyn Platform,
    http: &reqwest::Client,
    runtime: &dyn Runtime,
    dir: &Path,
    mirrors: &Mirrors,
    progress: &mut impl FnMut(Progress),
) -> anyhow::Result<()> {
    let corepack = dir.join(node::COREPACK_DIR);
    if runtime.kind() == RuntimeKind::Node
        && dir.join(runtime.binary()).exists()
        && !corepack.exists()
    {
        let bytes = download(http, &mirrors.corepack, progress).await?;
        progress(Progress::Extracting);
        platform
            .extract_tar_gz(&bytes, &corepack, 1)
            .context("unpacking corepack")?;
    }
    link(platform, runtime, dir)
}

/// Makes the runtime's links that are missing from `dir`, so toolchains installed before a
/// link was introduced gain it too.
pub fn link(platform: &dyn Platform, runtime: &dyn Runtime, dir: &Path) -> anyhow::Result<()> {
    for (name, target) in runtime.links() {
        let path = dir.join(name);
        if path.symlink_metadata().is_ok() {
            continue;
        }
        platform
            .symlink_swap(Path::new(target), &path)
            .with_context(|| format!("linking {name} beside {}", runtime.binary()))?;
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn size_of(path: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        total += if meta.is_dir() {
            size_of(&entry.path())?
        } else {
            meta.len()
        };
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::provision::write_units;
    use crate::apps::tests::new_app;
    use crate::detect::RepoTree;
    use crate::github::tests::state;
    use crate::release::noble_gate;
    use crate::runtime::{Detection, Phase, bun::Bun, node};
    use ferrum_platform::{Arch, FakePlatform};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub struct Downloads {
        pub base: String,
        hits: Arc<AtomicUsize>,
    }

    impl Downloads {
        pub fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }

        pub fn mirrors(&self) -> Mirrors {
            Mirrors {
                node_dist: self.base.clone(),
                bun_releases: self.base.clone(),
                dotnet_script: format!("{}/dotnet-install.sh", self.base),
                corepack: format!("{}/corepack.tgz", self.base),
            }
        }
    }

    fn tarball() -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for (path, data) in [
            ("node-v22.11.0-linux-x64/bin/node", &b"#!node"[..]),
            (
                "node-v22.11.0-linux-x64/lib/node_modules/corepack/dist/pnpm.js",
                &b"#!node"[..],
            ),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, path, data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    pub async fn stub_downloads() -> Downloads {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let body = tarball();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let script = request.lines().next().is_some_and(|l| l.contains(".sh "));
                let payload: &[u8] = if script { b"#!/bin/bash\n" } else { &body };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(payload).await;
                let _ = socket.shutdown().await;
            }
        });
        Downloads { base, hits }
    }

    fn target() -> Target {
        Target {
            arch: Arch::X86_64,
            baseline: false,
        }
    }

    #[test]
    fn toolchains_live_under_the_data_directory_and_never_system_wide() {
        let d = Store::default().dir(RuntimeKind::Node, "22.11.0");
        assert!(d.starts_with(crate::DATA_DIR));
        assert_eq!(d, Path::new("/var/lib/ferrum/runtimes/node/22.11.0"));
    }

    #[tokio::test]
    async fn a_node_without_corepack_gets_it_and_pnpm_and_yarn_beside_node() {
        let downloads = stub_downloads().await;
        let (dir, state) = state().await;
        let store = Store::at(dir.path().join("runtimes"));
        let platform = FakePlatform::new();
        let installed = store.dir(RuntimeKind::Node, "26.0.0");
        std::fs::create_dir_all(installed.join("bin")).unwrap();
        std::fs::write(installed.join("bin/node"), "#!").unwrap();
        record(&state, RuntimeKind::Node, "26.0.0", &installed, 2)
            .await
            .unwrap();

        let http = crate::http::client();
        let gate = noble_gate();
        ensure(
            &state,
            &platform,
            &http,
            &store,
            &gate,
            &node::Node,
            "26.0.0",
            target(),
            &downloads.mirrors(),
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(downloads.hits(), 1);
        assert!(installed.join(node::COREPACK_DIR).exists());
        let calls = platform.calls();
        for shim in ["pnpm", "yarn"] {
            let link = format!(
                "symlink_swap ../lib/node_modules/corepack/dist/{shim}.js {}",
                installed.join("bin").join(shim).display()
            );
            assert!(calls.contains(&link), "{calls:#?}");
        }
    }

    #[tokio::test]
    async fn ensure_downloads_once_and_reuses_after() {
        let downloads = stub_downloads().await;
        let (dir, state) = state().await;
        let store = Store::at(dir.path().join("runtimes"));
        let platform = FakePlatform::new();
        let http = crate::http::client();
        let mirrors = downloads.mirrors();
        let gate = noble_gate();

        let first = ensure(
            &state,
            &platform,
            &http,
            &store,
            &gate,
            &node::Node,
            "22.11.0",
            target(),
            &mirrors,
            |_| {},
        )
        .await
        .unwrap();
        let second = ensure(
            &state,
            &platform,
            &http,
            &store,
            &gate,
            &node::Node,
            "22.11.0",
            target(),
            &mirrors,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(first, second);
        assert_eq!(first, store.dir(RuntimeKind::Node, "22.11.0"));
        assert!(first.join("bin/node").exists());
        assert!(!store.partial(RuntimeKind::Node, "22.11.0").exists());
        assert_eq!(
            downloads.hits(),
            1,
            "an installed toolchain must not be fetched again"
        );
        assert_eq!(platform.calls_matching("extract_tar_gz").len(), 1);

        let listed = installed(&state).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].version, "22.11.0");
        assert!(listed[0].size_bytes > 0);
        assert!(listed[0].installed_at.ends_with('Z'));
    }

    #[tokio::test]
    async fn a_failed_extraction_leaves_no_half_installed_toolchain() {
        let downloads = stub_downloads().await;
        let (dir, state) = state().await;
        let store = Store::at(dir.path().join("runtimes"));
        let platform = FakePlatform::new();
        platform.fail_next("extract_tar_gz");

        let result = ensure(
            &state,
            &platform,
            &crate::http::client(),
            &store,
            &noble_gate(),
            &node::Node,
            "22.11.0",
            target(),
            &downloads.mirrors(),
            |_| {},
        )
        .await;
        assert!(result.is_err());
        assert!(
            installed(&state).await.unwrap().is_empty(),
            "a toolchain is recorded only after it exists"
        );
        assert!(!store.partial(RuntimeKind::Node, "22.11.0").exists());
        assert!(!store.dir(RuntimeKind::Node, "22.11.0").exists());
    }

    #[tokio::test]
    async fn progress_reports_bytes_and_the_stated_size() {
        let downloads = stub_downloads().await;
        let (dir, state) = state().await;
        let store = Store::at(dir.path().join("runtimes"));
        let mut seen = Vec::new();
        ensure(
            &state,
            &FakePlatform::new(),
            &crate::http::client(),
            &store,
            &noble_gate(),
            &node::Node,
            "22.11.0",
            target(),
            &downloads.mirrors(),
            |p| seen.push(p),
        )
        .await
        .unwrap();
        assert!(matches!(
            seen.first(),
            Some(Progress::Downloading { total: Some(_), .. })
        ));
        assert!(seen.contains(&Progress::Extracting));
        assert_eq!(seen.last(), Some(&Progress::Ready));
        let last_download = seen
            .iter()
            .rev()
            .find_map(|p| match p {
                Progress::Downloading { received, total } => Some((*received, *total)),
                _ => None,
            })
            .unwrap();
        assert_eq!(Some(last_download.0), last_download.1);
    }

    #[tokio::test]
    async fn a_version_the_runtime_cannot_install_is_refused_before_any_download() {
        let downloads = stub_downloads().await;
        let (dir, state) = state().await;
        let store = Store::at(dir.path().join("runtimes"));
        let result = ensure(
            &state,
            &FakePlatform::new(),
            &crate::http::client(),
            &store,
            &noble_gate(),
            &node::Node,
            "22",
            target(),
            &downloads.mirrors(),
            |_| {},
        )
        .await;
        assert!(result.is_err());
        assert_eq!(downloads.hits(), 0);
    }

    #[tokio::test]
    async fn a_missing_binary_after_extraction_is_an_error() {
        let downloads = stub_downloads().await;
        let (dir, state) = state().await;
        let store = Store::at(dir.path().join("runtimes"));
        struct WrongBinary;
        impl Runtime for WrongBinary {
            fn kind(&self) -> RuntimeKind {
                RuntimeKind::Bun
            }
            fn detect(&self, _: &RepoTree) -> Option<Detection> {
                None
            }
            fn source(&self, _: &str, _: Target, _: &Path, mirrors: &Mirrors) -> Option<Source> {
                Some(Source::Archive {
                    url: format!("{}/x.tar.gz", mirrors.bun_releases),
                    format: ArchiveFormat::TarGz,
                    strip_components: 1,
                })
            }
            fn binary(&self) -> &'static str {
                "bun"
            }
            fn valid_version(&self, _: &str) -> bool {
                true
            }
            fn env_for(&self, _: Phase, _: &Path, _: Option<u16>) -> Vec<(String, String)> {
                Vec::new()
            }
        }
        let e = ensure(
            &state,
            &FakePlatform::new(),
            &crate::http::client(),
            &store,
            &noble_gate(),
            &WrongBinary,
            "1.0.0",
            target(),
            &downloads.mirrors(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains("did not produce bun"), "{e}");
        assert!(installed(&state).await.unwrap().is_empty());
    }

    struct Linked;
    impl Runtime for Linked {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Bun
        }
        fn detect(&self, _: &RepoTree) -> Option<Detection> {
            None
        }
        fn source(&self, _: &str, _: Target, _: &Path, mirrors: &Mirrors) -> Option<Source> {
            Some(Source::Archive {
                url: format!("{}/x.tar.gz", mirrors.bun_releases),
                format: ArchiveFormat::TarGz,
                strip_components: 1,
            })
        }
        fn binary(&self) -> &'static str {
            "bin/node"
        }
        fn links(&self) -> &'static [(&'static str, &'static str)] {
            &[("node", "bin/node")]
        }
        fn valid_version(&self, _: &str) -> bool {
            true
        }
        fn env_for(&self, _: Phase, _: &Path, _: Option<u16>) -> Vec<(String, String)> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn a_runtime_s_links_are_made_before_the_toolchain_moves_into_place_and_only_when_missing()
     {
        let downloads = stub_downloads().await;
        let (dir, state) = state().await;
        let store = Store::at(dir.path().join("runtimes"));
        let platform = FakePlatform::new();
        let installed_at = ensure(
            &state,
            &platform,
            &crate::http::client(),
            &store,
            &noble_gate(),
            &Linked,
            "1.0.0",
            target(),
            &downloads.mirrors(),
            |_| {},
        )
        .await
        .unwrap();
        let partial = store.partial(RuntimeKind::Bun, "1.0.0");
        assert_eq!(
            platform.calls_matching("symlink_swap"),
            vec![format!(
                "symlink_swap bin/node {}",
                partial.join("node").display()
            )]
        );

        std::os::unix::fs::symlink("bin/node", installed_at.join("node")).unwrap();
        link(&platform, &Linked, &installed_at).unwrap();
        assert_eq!(platform.calls_matching("symlink_swap").len(), 1);
        assert_eq!(Bun.links(), &[("node", "bun"), ("bunx", "bun")]);
    }

    #[tokio::test]
    async fn two_installs_of_one_version_started_together_download_once_into_one_directory() {
        let downloads = stub_downloads().await;
        let (dir, state) = state().await;
        let store = Store::at(dir.path().join("runtimes"));
        let platform = FakePlatform::new();
        let http = crate::http::client();
        let mirrors = downloads.mirrors();
        let gate = noble_gate();
        let install = || {
            ensure(
                &state,
                &platform,
                &http,
                &store,
                &gate,
                &Linked,
                "1.4.5",
                target(),
                &mirrors,
                |_| {},
            )
        };

        let (first, second) = tokio::join!(install(), install());

        assert_eq!(first.unwrap(), second.unwrap());
        assert_eq!(downloads.hits(), 1);
        let dirs: Vec<_> = std::fs::read_dir(dir.path().join("runtimes/bun"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(dirs, ["1.4.5"]);
        let listed = installed(&state).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            (listed[0].kind, listed[0].version.as_str()),
            (RuntimeKind::Bun, "1.4.5")
        );
    }

    #[tokio::test]
    async fn a_version_is_installing_only_while_an_install_holds_its_lock() {
        let downloads = stub_downloads().await;
        let (dir, state) = state().await;
        let store = Store::at(dir.path().join("runtimes"));
        let this = (RuntimeKind::Bun, "7.0.1".to_string());
        let mut seen = Vec::new();

        ensure(
            &state,
            &FakePlatform::new(),
            &crate::http::client(),
            &store,
            &noble_gate(),
            &Linked,
            "7.0.1",
            target(),
            &downloads.mirrors(),
            |_| seen.push(installing().contains(&this)),
        )
        .await
        .unwrap();

        assert!(
            !seen.is_empty() && seen.iter().all(|listed| *listed),
            "{seen:?}"
        );
        assert!(!installing().contains(&this));
        let _held = lock(RuntimeKind::Bun, "7.0.1").await;
        assert!(!installing().contains(&this));
    }

    fn settled(reasons: Vec<InUse>) -> Vec<InUse> {
        reasons
            .into_iter()
            .filter(|r| !matches!(r, InUse::Installing { .. }))
            .collect()
    }

    async fn recorded(state: &State, kind: RuntimeKind, version: &str) {
        record(
            state,
            kind,
            version,
            &Store::default().dir(kind, version),
            1,
        )
        .await
        .unwrap();
    }

    async fn ledger(state: &State) -> App {
        crate::apps::create(state, new_app("ledger", &[("/", "main", false)]))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_unit_keeps_the_bun_written_into_it_on_path_after_a_newer_bun_installs() {
        let (_dir, state) = state().await;
        let platform = FakePlatform::new();
        recorded(&state, RuntimeKind::Bun, "1.4.5").await;
        let app = ledger(&state).await;
        write_units(&state, &platform, &app).await.unwrap();
        recorded(&state, RuntimeKind::Bun, "1.4.6").await;

        let reasons = settled(
            in_use(&state, &platform, RuntimeKind::Bun, "1.4.5")
                .await
                .unwrap(),
        );
        assert_eq!(
            reasons,
            [InUse::OnPath {
                app: "ledger".into(),
                command: "bun".into()
            }]
        );
        assert_eq!(reasons[0].to_string(), "On PATH for ledger's bun commands");
        assert!(
            settled(
                in_use(&state, &platform, RuntimeKind::Bun, "1.4.6")
                    .await
                    .unwrap()
            )
            .is_empty()
        );
    }

    #[tokio::test]
    async fn every_app_configured_with_a_version_is_named() {
        let (_dir, state) = state().await;
        for slug in ["tabs-pro", "kampusone"] {
            crate::apps::create(
                &state,
                crate::apps::NewApp {
                    runtime: RuntimeKind::Bun,
                    toolchain: RuntimeKind::Bun,
                    runtime_version: "1.4.5".into(),
                    ..new_app(slug, &[("/", "main", false)])
                },
            )
            .await
            .unwrap();
        }
        let reasons = settled(
            in_use(&state, &FakePlatform::new(), RuntimeKind::Bun, "1.4.5")
                .await
                .unwrap(),
        );
        assert_eq!(
            reasons,
            [InUse::Apps(vec!["kampusone".into(), "tabs-pro".into()])]
        );
        assert_eq!(reasons[0].to_string(), "In use by kampusone, tabs-pro");
    }

    #[tokio::test]
    async fn every_version_is_in_use_while_a_deploy_or_an_install_runs() {
        let (_dir, state) = state().await;
        let platform = FakePlatform::new();
        let app = ledger(&state).await;
        let reasons = || in_use(&state, &platform, RuntimeKind::Bun, "1.4.4");
        assert!(settled(reasons().await.unwrap()).is_empty());

        let d = crate::deploy::create(
            &state,
            &app,
            crate::deploy::Trigger::Manual,
            "main",
            &crate::deploy::tests::commit("a3f9c2d4"),
        )
        .await
        .unwrap();
        crate::deploy::enter(&state, &d.id, crate::deploy::DeployState::Building)
            .await
            .unwrap();
        assert_eq!(settled(reasons().await.unwrap()), [InUse::DeployRunning]);
        assert_eq!(InUse::DeployRunning.to_string(), "A deploy is running");

        let installing = InUse::Installing {
            runtime: "Bun".into(),
            version: "1.3.5".into(),
        };
        let started = Installing::start(RuntimeKind::Bun, "1.3.5");
        assert!(reasons().await.unwrap().contains(&installing));
        assert_eq!(installing.to_string(), "Bun 1.3.5 is installing");
        drop(started);
        assert!(!reasons().await.unwrap().contains(&installing));
    }

    #[tokio::test]
    async fn a_version_only_a_kept_release_ran_on_is_not_in_use() {
        let (_dir, state) = state().await;
        let platform = FakePlatform::new();
        recorded(&state, RuntimeKind::Node, "20.18.0").await;
        let app = ledger(&state).await;
        let older = App {
            runtime_version: "20.18.0".into(),
            ..app.clone()
        };
        crate::deploy::releases::record(&state, &older, Path::new("/r/old"), "v1", "a1", None)
            .await
            .unwrap();
        let current =
            crate::deploy::releases::record(&state, &app, Path::new("/r/new"), "v2", "b2", None)
                .await
                .unwrap();
        crate::deploy::releases::set_current(&state, &app.id, Some(&current.id))
            .await
            .unwrap();
        write_units(&state, &platform, &app).await.unwrap();

        assert!(
            settled(
                in_use(&state, &platform, RuntimeKind::Node, "20.18.0")
                    .await
                    .unwrap()
            )
            .is_empty()
        );
        assert_eq!(
            settled(
                in_use(&state, &platform, RuntimeKind::Node, "22.11.0")
                    .await
                    .unwrap()
            ),
            [InUse::Apps(vec!["ledger".into()])]
        );
    }

    #[tokio::test]
    async fn an_app_whose_commands_name_the_other_tool_gets_its_newest_installed_toolchain() {
        let (_dir, state) = state().await;
        let store = Store::at("/r");
        let app = crate::apps::tests::app("ledger");
        assert_eq!(app.toolchain, RuntimeKind::Node);
        assert_eq!(app.processes[0].start(), Some("bun run start"));
        assert_eq!(extra_for(&state, &store, &app).await.unwrap(), None);

        for version in ["1.9.3", "1.10.0"] {
            record(
                &state,
                RuntimeKind::Bun,
                version,
                &store.dir(RuntimeKind::Bun, version),
                1,
            )
            .await
            .unwrap();
        }
        assert_eq!(
            extra_for(&state, &store, &app).await.unwrap(),
            Some(PathBuf::from("/r/bun/1.10.0"))
        );

        let mut node_only = app.clone();
        node_only.commands.install = Some("npm ci".into());
        node_only.commands.build = None;
        node_only.processes[0].kind = crate::apps::processes::ProcessKind::Command {
            start: "node server.js".into(),
        };
        assert_eq!(extra_for(&state, &store, &node_only).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_script_install_writes_the_installer_installs_packages_and_runs_it() {
        let downloads = stub_downloads().await;
        let (dir, state) = state().await;
        let store = Store::at(dir.path().join("runtimes"));
        let platform = FakePlatform::new();
        let partial = store.partial(RuntimeKind::Dotnet, "9.0");
        let e = ensure(
            &state,
            &platform,
            &crate::http::client(),
            &store,
            &noble_gate(),
            &crate::runtime::dotnet::Dotnet,
            "9.0",
            target(),
            &downloads.mirrors(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains("did not produce dotnet"), "{e}");

        let calls = platform.calls();
        let script = format!("write_file {}/install.sh 755", partial.display());
        let run = format!(
            "run_installer {}/install.sh --channel 9.0 --install-dir {} --no-path",
            partial.display(),
            partial.display()
        );
        let written = calls.iter().position(|c| c == &script).unwrap();
        let packages = calls
            .iter()
            .position(|c| c == "install_packages libicu")
            .unwrap();
        let ran = calls.iter().position(|c| c == &run).unwrap();
        assert!(written < packages && packages < ran, "{calls:#?}");
    }

    #[tokio::test]
    async fn removing_an_invalid_version_is_refused_even_if_recorded() {
        let (_dir, state) = state().await;
        let store = Store::at("/r");
        let platform = FakePlatform::new();
        record(
            &state,
            RuntimeKind::Bun,
            "../node",
            &store.dir(RuntimeKind::Bun, "../node"),
            1,
        )
        .await
        .unwrap();

        let removed = remove(&state, &platform, &store, RuntimeKind::Bun, "../node")
            .await
            .unwrap();
        assert_eq!(removed, Removal::NotInstalled);
        assert!(platform.calls_matching("remove_tree").is_empty());
    }
}
