pub mod custom;

use crate::{ACME_ROOT, SOCKET_PATH, acme};
use ferrum_platform::ubuntu::{NGINX_CONF_DIR, NGINX_UNIT};
use ferrum_platform::{KnownRelease, Platform, PlatformError, ServiceAction};
use std::path::{Path, PathBuf};

const ACME_CONF: &str = include_str!("../../../../packaging/nginx-acme.conf");
const PANEL_TMPL: &str = include_str!("../../../../packaging/nginx-panel.conf.tmpl");

const REPO_KEY_URL: &str = "https://nginx.org/keys/nginx_signing.key";

pub fn acme_conf_path() -> PathBuf {
    Path::new(NGINX_CONF_DIR).join("ferrum-acme.conf")
}

pub fn panel_conf_path() -> PathBuf {
    Path::new(NGINX_CONF_DIR).join("ferrum-panel.conf")
}

pub fn install(
    platform: &dyn Platform,
    release: &'static KnownRelease,
) -> Result<(), PlatformError> {
    platform.add_apt_repo(
        "nginx",
        REPO_KEY_URL,
        &format!(
            "https://nginx.org/packages/ubuntu {} nginx",
            release.codename
        ),
    )?;
    platform.install_packages(&["nginx"])?;
    platform.write_file(&acme_conf_path(), ACME_CONF, 0o644)?;
    platform.nginx_test()?;
    platform.service(ServiceAction::EnableNow, NGINX_UNIT)
}

/// The shipped defaults (the ACME root on 80, the refused handshake on 443) are rewritten
/// whenever the file on disk differs, so a box updated in place gets a newer one.
pub fn refresh_defaults(platform: &dyn Platform) -> Result<bool, PlatformError> {
    let path = acme_conf_path();
    if platform.read_file(&path)?.as_deref() == Some(ACME_CONF) {
        return Ok(false);
    }
    replace_and_reload(platform, &path, ACME_CONF)?;
    Ok(true)
}

pub fn render_panel_vhost(hostname: &str, cert_dir: &Path) -> String {
    PANEL_TMPL
        .replace("{{hostname}}", hostname)
        .replace("{{cert_dir}}", &cert_dir.to_string_lossy())
        .replace("{{acme_root}}", ACME_ROOT)
        .replace("{{upstream}}", &format!("unix:{SOCKET_PATH}"))
}

/// A no-op until setup has issued the certificate, and whenever the file already matches.
pub fn refresh_panel_vhost(platform: &dyn Platform, hostname: &str) -> Result<bool, PlatformError> {
    let cert_dir = acme::cert_dir(hostname);
    if !platform.file_exists(&cert_dir.join("fullchain.pem")) {
        return Ok(false);
    }
    let rendered = render_panel_vhost(hostname, &cert_dir);
    let path = panel_conf_path();
    if platform.read_file(&path)?.as_deref() == Some(rendered.as_str()) {
        return Ok(false);
    }
    replace_and_reload(platform, &path, &rendered)?;
    Ok(true)
}

pub fn write_and_reload(
    platform: &dyn Platform,
    path: &Path,
    contents: &str,
) -> Result<(), PlatformError> {
    platform.write_file(path, contents, 0o644)?;
    platform.nginx_test()?;
    platform.service(ServiceAction::Reload, NGINX_UNIT)
}

/// Like `write_and_reload`, but a config that fails `nginx -t` is rolled back to whatever was
/// there before so one bad site never takes the others down.
pub fn replace_and_reload(
    platform: &dyn Platform,
    path: &Path,
    contents: &str,
) -> Result<(), PlatformError> {
    let previous = platform.read_file(path)?;
    platform.write_file(path, contents, 0o644)?;
    if let Err(failed) = platform.nginx_test() {
        match previous {
            Some(old) => platform.write_file(path, &old, 0o644)?,
            None => platform.remove_file(path)?,
        }
        return Err(failed);
    }
    platform.service(ServiceAction::Reload, NGINX_UNIT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ACME_WEBROOT;
    use ferrum_platform::{FakePlatform, known_release};
    use std::path::Path;

    fn release(codename: &str) -> &'static KnownRelease {
        known_release(codename).unwrap()
    }

    #[test]
    fn install_adds_upstream_repo_before_installing() {
        let p = FakePlatform::new();
        install(&p, release("noble")).unwrap();
        let calls = p.calls();
        let repo = calls
            .iter()
            .position(|c| c.starts_with("add_apt_repo nginx"))
            .unwrap();
        let inst = calls
            .iter()
            .position(|c| c.starts_with("install_packages nginx"))
            .unwrap();
        assert!(repo < inst, "repo must be added before install: {calls:?}");
    }

    #[test]
    fn install_uses_the_resolute_nginx_suite_on_ubuntu_2604() {
        let p = FakePlatform::new();
        install(&p, release("resolute")).unwrap();
        assert!(p.calls().contains(
            &"add_apt_repo nginx https://nginx.org/keys/nginx_signing.key https://nginx.org/packages/ubuntu resolute nginx"
                .to_string()
        ));
    }

    #[test]
    fn install_serves_challenges_before_nginx_starts() {
        let p = FakePlatform::new();
        install(&p, release("noble")).unwrap();
        let calls = p.calls();
        let conf = calls
            .iter()
            .position(|c| c.contains("ferrum-acme.conf"))
            .unwrap();
        let start = calls
            .iter()
            .position(|c| c == "service enable-now nginx")
            .unwrap();
        assert!(conf < start, "{calls:?}");
    }

    #[test]
    fn panel_vhost_proxies_to_the_daemon_socket_and_serves_acme() {
        let conf = render_panel_vhost(
            "panel.example.com",
            Path::new("/var/lib/ferrum/certs/panel.example.com"),
        );
        assert!(conf.contains("server_name panel.example.com;"));
        assert!(conf.contains("proxy_pass http://unix:/run/ferrum/ferrum.sock;"));
        assert!(conf.contains("listen 443 ssl;"));
        assert!(conf.contains("http2 on;"));
        assert!(conf.contains("/var/lib/ferrum/certs/panel.example.com/fullchain.pem"));
        assert!(conf.contains("return 301 https://$host$request_uri;"));
        assert!(conf.contains("Strict-Transport-Security \"max-age=31536000\" always;"));
    }

    #[test]
    fn panel_vhost_carries_websocket_and_a_long_read_timeout() {
        let conf = render_panel_vhost("p.example.com", Path::new("/c"));
        assert!(conf.contains("proxy_set_header Upgrade $http_upgrade;"));
        assert!(conf.contains("proxy_set_header Connection $connection_upgrade;"));
        assert!(conf.contains("proxy_read_timeout 3600s;"));
        assert!(
            conf.contains("proxy_buffering off;"),
            "live logs reach the browser line by line"
        );
        assert_eq!(conf.matches("proxy_set_header Host $host;").count(), 1);
        assert_eq!(conf.matches("proxy_http_version 1.1;").count(), 1);
        assert_eq!(
            conf.matches("proxy_pass http://unix:/run/ferrum/ferrum.sock;")
                .count(),
            2
        );
    }

    #[test]
    fn the_restore_upload_alone_is_unlimited_and_unbuffered() {
        let conf = render_panel_vhost("p.example.com", Path::new("/c"));
        let restore = conf
            .find("location ~ ^/api/databases/[^/]+/restore$ {")
            .unwrap();
        let end = restore + conf[restore..].find('}').unwrap();
        let block = &conf[restore..end];
        assert!(block.contains("client_max_body_size 0;"), "{block}");
        assert!(block.contains("proxy_request_buffering off;"), "{block}");
        assert!(
            block.contains("proxy_pass http://unix:/run/ferrum/ferrum.sock;"),
            "{block}"
        );
        assert_eq!(conf.matches("client_max_body_size 0;").count(), 1);
        assert_eq!(conf.matches("proxy_request_buffering").count(), 1);
        assert!(conf.contains("client_max_body_size 64m;"));
    }

    #[test]
    fn the_panel_vhost_is_refreshed_only_once_a_certificate_exists_and_only_when_it_differs() {
        let p = FakePlatform::new();
        assert!(!refresh_panel_vhost(&p, "p.example.com").unwrap());
        assert!(p.calls_matching("write_file").is_empty());

        let cert = acme::cert_dir("p.example.com").join("fullchain.pem");
        p.write_file(&cert, "cert", 0o644).unwrap();
        p.write_file(&panel_conf_path(), "server {}", 0o644)
            .unwrap();
        assert!(refresh_panel_vhost(&p, "p.example.com").unwrap());
        let written = p.written(&panel_conf_path().to_string_lossy()).unwrap();
        assert!(written.contains("server_name p.example.com;"));
        assert_eq!(p.calls_matching("service reload nginx").len(), 1);

        assert!(!refresh_panel_vhost(&p, "p.example.com").unwrap());
        assert_eq!(p.calls_matching("service reload nginx").len(), 1);
    }

    #[test]
    fn a_refresh_nginx_rejects_leaves_the_old_vhost_in_place() {
        let p = FakePlatform::new();
        let cert = acme::cert_dir("p.example.com").join("fullchain.pem");
        p.write_file(&cert, "cert", 0o644).unwrap();
        p.write_file(&panel_conf_path(), "server {}", 0o644)
            .unwrap();
        p.fail_next("nginx_test");
        assert!(refresh_panel_vhost(&p, "p.example.com").is_err());
        assert_eq!(
            p.written(&panel_conf_path().to_string_lossy()).as_deref(),
            Some("server {}")
        );
        assert!(p.calls_matching("service reload nginx").is_empty());
    }

    #[test]
    fn panel_vhost_leaves_no_placeholder_behind() {
        let conf = render_panel_vhost("p.example.com", Path::new("/c"));
        assert!(!conf.contains("{{"), "{conf}");
    }

    #[test]
    fn the_upgrade_map_is_defined_exactly_once() {
        let panel = render_panel_vhost("p.example.com", Path::new("/c"));
        assert!(ACME_CONF.contains("map $http_upgrade $connection_upgrade"));
        assert!(!panel.contains("map $http_upgrade"));
    }

    #[test]
    fn an_unknown_name_on_443_gets_a_refused_handshake_and_a_stale_default_file_is_replaced() {
        let block = ACME_CONF.find("listen 443 ssl default_server;").unwrap();
        assert!(ACME_CONF[block..].contains("ssl_reject_handshake on;"));
        assert!(ACME_CONF.contains("listen [::]:443 ssl default_server;"));
        assert!(ACME_CONF.contains("listen 80 default_server;"));

        let p = FakePlatform::new();
        p.write_file(&acme_conf_path(), "server {}", 0o644).unwrap();
        assert!(refresh_defaults(&p).unwrap());
        assert_eq!(
            p.written(&acme_conf_path().to_string_lossy()).as_deref(),
            Some(ACME_CONF)
        );
        assert_eq!(p.calls_matching("service reload nginx").len(), 1);
        assert!(!refresh_defaults(&p).unwrap());
        assert_eq!(p.calls_matching("service reload nginx").len(), 1);
    }

    #[test]
    fn the_challenge_root_matches_the_shipped_config() {
        assert!(ACME_CONF.contains(&format!("root {ACME_ROOT};")));
        assert!(ACME_WEBROOT.starts_with(ACME_ROOT));
    }

    #[test]
    fn write_and_reload_validates_before_reloading() {
        let p = FakePlatform::new();
        write_and_reload(&p, Path::new("/etc/nginx/conf.d/x.conf"), "server {}").unwrap();
        let calls = p.calls();
        let w = calls
            .iter()
            .position(|c| c.starts_with("write_file"))
            .unwrap();
        let t = calls.iter().position(|c| c == "nginx_test").unwrap();
        let r = calls
            .iter()
            .position(|c| c == "service reload nginx")
            .unwrap();
        assert!(w < t && t < r, "{calls:?}");
    }

    #[test]
    fn a_replacement_that_fails_the_test_restores_the_previous_config() {
        let p = FakePlatform::new();
        let path = Path::new("/etc/nginx/conf.d/x.conf");
        replace_and_reload(&p, path, "good").unwrap();
        p.fail_next("nginx_test");
        assert!(replace_and_reload(&p, path, "bad").is_err());
        assert_eq!(
            p.written("/etc/nginx/conf.d/x.conf").as_deref(),
            Some("good")
        );
        assert_eq!(p.calls_matching("service reload nginx").len(), 1);
    }

    #[test]
    fn a_first_config_that_fails_the_test_is_removed() {
        let p = FakePlatform::new();
        let path = Path::new("/etc/nginx/conf.d/x.conf");
        p.fail_next("nginx_test");
        assert!(replace_and_reload(&p, path, "bad").is_err());
        assert!(p.removed("/etc/nginx/conf.d/x.conf"));
    }

    #[test]
    fn a_failing_config_test_prevents_the_reload() {
        let p = FakePlatform::new();
        p.fail_next("nginx_test");
        assert!(write_and_reload(&p, Path::new("/etc/nginx/conf.d/x.conf"), "bad").is_err());
        assert!(!p.calls().iter().any(|c| c == "service reload nginx"));
    }
}
