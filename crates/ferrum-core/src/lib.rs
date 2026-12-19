pub mod acme;
pub mod apps;
pub mod certs;
pub mod credentials;
pub mod deploy;
pub mod detect;
pub mod dns;
pub mod dns_providers;
pub mod enrollment;
pub mod events;
pub mod github;
pub mod host;
pub mod http;
pub mod logs;
pub mod manifest;
pub mod metrics;
pub mod nginx;
pub mod postgres;
pub mod push;
pub mod reach;
pub mod redis;
pub mod release;
pub mod runtime;
mod secret;
pub mod secrets;
pub mod security;
pub mod sessions;
pub mod settings;
pub mod setup;
pub mod state;
pub mod swap;
pub mod time;
pub mod tokens;
pub mod update;
pub mod upgrade;
pub mod users;

/// Only root can create a file here, so nothing else can stand in for the daemon.
pub const SOCKET_DIR: &str = "/run/ferrum";
pub const SOCKET_PATH: &str = "/run/ferrum/ferrum.sock";

pub const FERRUM_UNIT: &str = "ferrum";

pub const DATA_DIR: &str = "/var/lib/ferrum";
pub const ACME_ROOT: &str = "/var/lib/ferrum/acme";
pub const ACME_WEBROOT: &str = "/var/lib/ferrum/acme/.well-known/acme-challenge";
pub const CERTS_DIR: &str = "/var/lib/ferrum/certs";
pub const APPS_DIR: &str = "/var/lib/ferrum/apps";
pub const REDIS_DIR: &str = "/var/lib/ferrum/redis";
pub const SNAPSHOTS_DIR: &str = "/var/lib/ferrum/snapshots";
pub const PAGES_DIR: &str = "/var/lib/ferrum/pages";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_managed_path_lives_under_the_data_directory() {
        for p in [
            ACME_ROOT,
            ACME_WEBROOT,
            CERTS_DIR,
            APPS_DIR,
            REDIS_DIR,
            SNAPSHOTS_DIR,
            PAGES_DIR,
            runtime::toolchain::RUNTIMES_DIR,
        ] {
            assert!(p.starts_with(DATA_DIR), "{p}");
        }
    }

    #[test]
    fn the_daemon_socket_lives_in_its_directory() {
        assert!(SOCKET_PATH.starts_with(SOCKET_DIR));
    }
}
