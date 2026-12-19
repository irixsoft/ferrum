use ferrum_platform::ubuntu::{REDIS_DISTRO_UNIT, REDIS_KEY_URL, REDIS_SERVER, redis_repo_line};
use ferrum_platform::{KnownRelease, Platform, ServiceAction};
use std::path::Path;

const REPO_NAME: &str = "redis";
const PACKAGE: &str = "redis";

pub fn installed(platform: &dyn Platform) -> bool {
    platform.file_exists(Path::new(REDIS_SERVER))
}

/// The distro unit is masked before the package lands, so its postinst never starts a default
/// instance on 6379.
pub fn ensure_installed(
    platform: &dyn Platform,
    release: &'static KnownRelease,
) -> anyhow::Result<()> {
    if installed(platform) {
        return Ok(());
    }
    platform.add_apt_repo(REPO_NAME, REDIS_KEY_URL, &redis_repo_line(release.codename))?;
    platform.service(ServiceAction::Mask, REDIS_DISTRO_UNIT)?;
    platform.install_packages(&[PACKAGE])?;
    platform.set_sysctl(super::OVERCOMMIT.0, super::OVERCOMMIT.1)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrum_platform::{FakePlatform, known_release};

    fn release(codename: &str) -> &'static KnownRelease {
        known_release(codename).unwrap()
    }

    #[test]
    fn the_distro_redis_is_masked_before_it_can_take_6379() {
        let p = FakePlatform::new();
        ensure_installed(&p, release("noble")).unwrap();
        let calls = p.calls();
        let repo = calls
            .iter()
            .position(|c| {
                c == "add_apt_repo redis https://packages.redis.io/keys/deb https://packages.redis.io/deb noble main"
            })
            .unwrap();
        let mask = calls
            .iter()
            .position(|c| c == "service mask redis-server")
            .unwrap();
        let pkg = calls
            .iter()
            .position(|c| c == "install_packages redis")
            .unwrap();
        let sysctl = calls
            .iter()
            .position(|c| c == "set_sysctl vm.overcommit_memory 1")
            .unwrap();
        assert!(repo < mask && mask < pkg && pkg < sysctl, "{calls:#?}");
    }

    #[test]
    fn install_uses_the_resolute_redis_suite_on_ubuntu_2604() {
        let p = FakePlatform::new();
        ensure_installed(&p, release("resolute")).unwrap();
        assert!(p.calls().contains(
            &"add_apt_repo redis https://packages.redis.io/keys/deb https://packages.redis.io/deb resolute main"
                .to_string()
        ));
    }

    #[test]
    fn an_installed_redis_is_left_alone() {
        let p = FakePlatform::new();
        p.write_file(Path::new(REDIS_SERVER), "", 0o755).unwrap();
        ensure_installed(&p, release("noble")).unwrap();
        assert!(p.calls_matching("install_packages").is_empty());
        assert!(p.calls_matching("add_apt_repo").is_empty());
        assert!(p.calls_matching("set_sysctl").is_empty());
    }
}
