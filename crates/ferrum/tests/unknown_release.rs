mod support;

use axum::http::StatusCode;
use ferrum_core::release::{Gate, HostRelease, banner_sentence};
use ferrum_core::setup;
use ferrum_platform::ubuntu::GIT;
use ferrum_platform::{Exit, Platform};
use std::path::Path;
use support::{
    HOSTNAME, Harness, NO_GITHUB, StubDownloads, StubGithub, StubHealth, harness_with_gate,
    new_app_json, soft_passkey,
};

const UNKNOWN_VERSION: &str = "25.10";

fn unknown_gate() -> Gate {
    Gate::new(HostRelease {
        version: UNKNOWN_VERSION.into(),
        codename: "questing".into(),
        pretty_name: "Ubuntu 25.10".into(),
        known: None,
    })
}

async fn signed_in_unknown_release(github_base: &str, downloads_base: &str) -> (Harness, String) {
    let h = harness_with_gate(github_base, downloads_base, unknown_gate()).await;
    setup::set_hostname(&h.db, HOSTNAME).await.unwrap();
    let link = h.enrollment("Saeed").await;
    let mut key = soft_passkey();
    let cookie = h.register(&mut key, &link).await.session_cookie().unwrap();
    (h, cookie)
}

#[tokio::test]
async fn the_host_status_carries_the_banner_sentence_on_an_unknown_release() {
    let (h, cookie) = signed_in_unknown_release(NO_GITHUB, NO_GITHUB).await;
    let host = h.get_with_cookie("/api/host", &cookie).await;
    assert_eq!(host.status, StatusCode::OK, "{}", host.json);
    let release = &host.json["release"];
    assert_eq!(release["version"], UNKNOWN_VERSION);
    assert_eq!(release["codename"], "questing");
    assert_eq!(release["known"], false);
    assert_eq!(release["banner"], banner_sentence(UNKNOWN_VERSION));
    assert_eq!(release["upgrade_notice"], false);
}

#[tokio::test]
async fn installs_and_hardening_switches_answer_conflict_with_the_banner_sentence_and_touch_nothing()
 {
    let downloads = StubDownloads::start().await;
    let (h, cookie) = signed_in_unknown_release(NO_GITHUB, &downloads.base).await;
    h.create_app("ledger", &cookie).await;

    let expected = banner_sentence(UNKNOWN_VERSION);

    assert_eq!(h.get("/api/health").await.status, StatusCode::OK);
    assert_eq!(
        h.get_with_cookie("/api/apps/ledger", &cookie).await.status,
        StatusCode::OK
    );

    let postgres = h
        .post_with_cookie("/api/postgres/install", "", &cookie)
        .await;
    assert_eq!(postgres.status, StatusCode::CONFLICT, "{}", postgres.json);
    assert_eq!(postgres.json["error"], expected);

    let redis = h
        .post_with_cookie("/api/apps/ledger/redis", "{}", &cookie)
        .await;
    assert_eq!(redis.status, StatusCode::CONFLICT, "{}", redis.json);
    assert_eq!(redis.json["error"], expected);

    for path in [
        "/api/runtimes/node/22.12.0",
        "/api/runtimes/bun/1.4.5",
        "/api/runtimes/dotnet/10.0",
    ] {
        let runtime = h.post_with_cookie(path, "", &cookie).await;
        assert_eq!(
            runtime.status,
            StatusCode::CONFLICT,
            "{path}: {}",
            runtime.text
        );
        assert_eq!(runtime.json["error"], expected);
    }

    for path in [
        "/api/security/firewall",
        "/api/security/fail2ban",
        "/api/security/updates",
    ] {
        let switch = h.post_with_cookie(path, "", &cookie).await;
        assert_eq!(
            switch.status,
            StatusCode::CONFLICT,
            "{path}: {}",
            switch.json
        );
        assert_eq!(switch.json["error"], expected);
    }

    let mut with_pkg: serde_json::Value = serde_json::from_str(&new_app_json("billing")).unwrap();
    with_pkg["packages"] = serde_json::json!(["ffmpeg"]);
    let create = h
        .post_with_cookie("/api/apps", &with_pkg.to_string(), &cookie)
        .await;
    assert_eq!(create.status, StatusCode::CONFLICT, "{}", create.json);
    assert_eq!(create.json["error"], expected);

    let patch = h
        .patch_with_cookie("/api/apps/ledger", r#"{"packages":["ffmpeg"]}"#, &cookie)
        .await;
    assert_eq!(patch.status, StatusCode::CONFLICT, "{}", patch.json);
    assert_eq!(patch.json["error"], expected);

    assert_eq!(downloads.hits(), 0);
    assert!(h.platform.calls_matching("add_apt_repo").is_empty());
    assert!(h.platform.calls_matching("install_packages").is_empty());
}

#[tokio::test]
async fn a_deploy_whose_ferrum_toml_names_an_uninstalled_package_is_refused_with_the_banner_sentence()
 {
    let github = StubGithub::start().await;
    let (h, cookie) = signed_in_unknown_release(&github.base, NO_GITHUB).await;
    h.connect_github().await;
    h.platform.write_file(Path::new(GIT), "", 0o755).unwrap();
    h.platform.answer_installed(&["ffmpeg"]);

    let mut body: serde_json::Value = serde_json::from_str(&new_app_json("ledger")).unwrap();
    body["follow_repo_file"] = true.into();
    body["packages"] = serde_json::json!(["ffmpeg"]);
    h.create_app_from(&body.to_string(), &cookie).await;

    h.platform
        .serve_clone(&[("ferrum.toml", "packages = [\"ffmpeg\", \"libvips42\"]\n")]);

    let res = h
        .post_with_cookie("/api/apps/ledger/deploys", "", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    let id = res.json["id"].as_str().unwrap();

    let done = h.wait_for_deploy(id, &cookie).await;
    assert_eq!(done["outcome"], "Failed", "{done}");
    assert_eq!(done["failure_reason"], banner_sentence(UNKNOWN_VERSION));
    assert!(h.platform.calls_matching("add_apt_repo").is_empty());
    assert!(h.platform.calls_matching("install_packages").is_empty());

    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(app.json["packages"], serde_json::json!(["ffmpeg"]));
}

#[tokio::test]
async fn a_deploy_whose_packages_and_toolchain_are_installed_goes_live_on_an_unknown_release() {
    let github = StubGithub::start().await;
    let (h, cookie) = signed_in_unknown_release(&github.base, NO_GITHUB).await;
    h.connect_github().await;
    h.platform.write_file(Path::new(GIT), "", 0o755).unwrap();
    h.platform.answer_installed(&["ffmpeg"]);

    let mut body: serde_json::Value = serde_json::from_str(&new_app_json("ledger")).unwrap();
    body["follow_repo_file"] = true.into();
    body["packages"] = serde_json::json!(["ffmpeg"]);
    h.create_app_from(&body.to_string(), &cookie).await;

    let health = StubHealth::start(200).await;
    h.force_port("ledger", health.port).await;
    h.platform
        .serve_clone(&[("ferrum.toml", "packages = [\"ffmpeg\"]\n")]);
    h.platform
        .script_run("bun run build", &["Compiled"], Exit::Code(0));
    h.platform.set_active("ferrum-app-ledger-web");

    let res = h
        .post_with_cookie("/api/apps/ledger/deploys", "", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    let id = res.json["id"].as_str().unwrap();

    let done = h.wait_for_deploy(id, &cookie).await;
    assert_eq!(done["outcome"], "Live", "{done}");
    assert_eq!(done["steps"][2]["status"], "skipped");
    assert!(health.hits() >= 1);
    assert!(h.platform.calls_matching("add_apt_repo").is_empty());
    assert!(h.platform.calls_matching("install_packages").is_empty());
}
