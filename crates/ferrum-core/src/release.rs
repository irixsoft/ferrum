use ferrum_platform::ubuntu::OS_RELEASE;
use ferrum_platform::{KnownRelease, Platform, known_release, parse_os_release};
use serde::{Serialize, Serializer};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{OwnedRwLockWriteGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub fn banner_sentence(version: &str) -> String {
    format!(
        "This server runs Ubuntu {version}, which this version of Ferrum does not support yet. Apps keep running; installing PostgreSQL, Redis, packages and toolchains is paused until Ferrum supports it."
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostRelease {
    pub version: String,
    pub codename: String,
    pub pretty_name: String,
    #[serde(serialize_with = "serialize_known")]
    pub known: Option<&'static KnownRelease>,
}

fn serialize_known<S: Serializer>(
    known: &Option<&'static KnownRelease>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_bool(known.is_some())
}

impl HostRelease {
    pub fn detect(platform: &dyn Platform) -> Self {
        let text = platform
            .read_file(Path::new(OS_RELEASE))
            .ok()
            .flatten()
            .unwrap_or_default();
        let Some(os) = parse_os_release(&text) else {
            return Self {
                version: "unknown".into(),
                codename: String::new(),
                pretty_name: "an unrecognised system".into(),
                known: None,
            };
        };
        let known = (os.id == "ubuntu")
            .then(|| known_release(&os.codename).filter(|r| r.version == os.version_id))
            .flatten();
        Self {
            version: os.version_id,
            codename: os.codename,
            pretty_name: os.pretty_name,
            known,
        }
    }

    pub fn from_known(release: &'static KnownRelease) -> Self {
        Self {
            version: release.version.into(),
            codename: release.codename.into(),
            pretty_name: format!("Ubuntu {} LTS", release.version),
            known: Some(release),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReleaseError {
    #[error("{sentence}")]
    Unknown { sentence: String },
}

#[derive(Clone)]
pub struct Gate {
    release: Arc<HostRelease>,
    lock: Arc<RwLock<()>>,
}

impl Gate {
    pub fn new(release: HostRelease) -> Self {
        Self {
            release: Arc::new(release),
            lock: Arc::new(RwLock::new(())),
        }
    }

    pub fn release(&self) -> &HostRelease {
        &self.release
    }

    pub fn known(&self) -> Result<&'static KnownRelease, ReleaseError> {
        self.release.known.ok_or_else(|| ReleaseError::Unknown {
            sentence: banner_sentence(&self.release.version),
        })
    }

    pub async fn apt(
        &self,
    ) -> Result<(RwLockReadGuard<'_, ()>, &'static KnownRelease), ReleaseError> {
        let release = self.known()?;
        let guard = self.lock.read().await;
        Ok((guard, release))
    }

    pub async fn settled(&self) {
        let _ = self.lock.read().await;
    }

    pub async fn repairing(&self) -> RwLockWriteGuard<'_, ()> {
        self.lock.write().await
    }

    pub async fn acquire_repair(&self) -> OwnedRwLockWriteGuard<()> {
        self.lock.clone().write_owned().await
    }
}

#[cfg(test)]
pub(crate) fn noble_gate() -> Gate {
    Gate::new(HostRelease::from_known(
        known_release("noble").expect("noble is in the known table"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrum_platform::FakePlatform;

    #[test]
    fn banner_sentence_names_the_ubuntu_version() {
        assert_eq!(
            banner_sentence("28.04"),
            "This server runs Ubuntu 28.04, which this version of Ferrum does not support yet. Apps keep running; installing PostgreSQL, Redis, packages and toolchains is paused until Ferrum supports it."
        );
    }

    #[tokio::test]
    async fn an_unknown_release_has_no_known_entry_and_its_gate_refuses_apt() {
        let p = FakePlatform::new();
        p.write_file(
            Path::new(OS_RELEASE),
            "PRETTY_NAME=\"Ubuntu 25.10\"\nID=ubuntu\nVERSION_ID=\"25.10\"\nVERSION_CODENAME=questing\n",
            0o644,
        )
        .unwrap();
        let release = HostRelease::detect(&p);
        assert_eq!(release.version, "25.10");
        assert_eq!(release.codename, "questing");
        assert_eq!(release.pretty_name, "Ubuntu 25.10");
        assert_eq!(release.known, None);
        assert_eq!(serde_json::to_value(&release).unwrap()["known"], false);

        let gate = Gate::new(release);
        let expected = ReleaseError::Unknown {
            sentence: banner_sentence("25.10"),
        };
        assert_eq!(gate.known().unwrap_err(), expected);
        assert_eq!(gate.apt().await.unwrap_err(), expected);

        p.write_file(
            Path::new(OS_RELEASE),
            "PRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nID=ubuntu\nVERSION_ID=\"24.04\"\nVERSION_CODENAME=noble\n",
            0o644,
        )
        .unwrap();
        let known = HostRelease::detect(&p);
        assert_eq!(known.known, known_release("noble"));
        assert_eq!(serde_json::to_value(&known).unwrap()["known"], true);
        let gate = Gate::new(known);
        let (_guard, table_entry) = gate.apt().await.unwrap();
        assert_eq!(table_entry, known_release("noble").unwrap());
    }
}
