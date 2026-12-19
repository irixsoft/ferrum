mod support;

use axum::http::StatusCode;
use ferrum_core::runtime::RuntimeKind;
use serde_json::{Value, json};
use support::{signed_in, signed_in_and_connected, signed_in_with_downloads};

#[tokio::test]
async fn installing_a_runtime_streams_progress_and_ends_with_ready() {
    let (h, cookie, downloads) = signed_in_with_downloads().await;
    let res = h
        .post_with_cookie("/api/runtimes/node/22.11.0", "", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text);
    assert!(
        res.header("content-type")
            .unwrap()
            .starts_with("text/event-stream"),
        "{:?}",
        res.header("content-type")
    );
    assert!(
        res.text.contains(r#""state":"downloading""#),
        "{}",
        res.text
    );
    assert!(res.text.contains(r#""state":"extracting""#), "{}", res.text);
    assert!(
        res.text.trim_end().ends_with(r#"data: {"state":"ready"}"#),
        "{}",
        res.text
    );
    assert_eq!(downloads.hits(), 1);
    assert!(
        h.toolchains
            .dir(RuntimeKind::Node, "22.11.0")
            .join("bin/node")
            .exists()
    );

    let listed = h.get_with_cookie("/api/runtimes", &cookie).await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.json["installed"][0]["kind"], "node");
    assert_eq!(listed.json["installed"][0]["version"], "22.11.0");
    assert!(listed.json["installed"][0]["size_bytes"].as_u64().unwrap() > 0);
    assert_eq!(listed.json["dotnet_channels"][0], "10.0");
}

#[tokio::test]
async fn installing_an_installed_version_says_so_and_downloads_nothing() {
    let (h, cookie, downloads) = signed_in_with_downloads().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.5").await;
    let res = h
        .post_with_cookie("/api/runtimes/bun/1.4.5", "", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.text);
    assert_eq!(res.json["error"], "Bun 1.4.5 is already installed.");
    assert_eq!(downloads.hits(), 0);
}

#[tokio::test]
async fn a_recorded_version_whose_directory_is_gone_installs_again() {
    let (h, cookie, downloads) = signed_in_with_downloads().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    std::fs::remove_dir_all(h.toolchains.dir(RuntimeKind::Node, "22.11.0")).unwrap();
    let res = h
        .post_with_cookie("/api/runtimes/node/22.11.0", "", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text);
    assert!(
        res.text.trim_end().ends_with(r#"data: {"state":"ready"}"#),
        "{}",
        res.text
    );
    assert_eq!(downloads.hits(), 1);
    assert!(
        h.toolchains
            .dir(RuntimeKind::Node, "22.11.0")
            .join("bin/node")
            .exists()
    );
}

#[tokio::test]
async fn a_failed_install_streams_the_failure_and_records_nothing() {
    let (h, cookie, downloads) = signed_in_with_downloads().await;
    h.platform.fail_next("extract_tar_gz");
    let res = h
        .post_with_cookie("/api/runtimes/node/22.11.0", "", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(res.text.contains(r#""state":"failed""#), "{}", res.text);
    assert_eq!(downloads.hits(), 1);
    let listed = h.get_with_cookie("/api/runtimes", &cookie).await;
    assert!(listed.json["installed"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn a_partial_version_or_unknown_runtime_is_refused_up_front() {
    let (h, cookie, downloads) = signed_in_with_downloads().await;
    assert_eq!(
        h.post_with_cookie("/api/runtimes/node/22", "", &cookie)
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        h.post_with_cookie("/api/runtimes/static/1.0.0", "", &cookie)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        h.post_with_cookie("/api/runtimes/python/3.12.0", "", &cookie)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(downloads.hits(), 0);
}

#[tokio::test]
async fn versions_resolve_from_each_vendor() {
    let (h, cookie, _downloads) = signed_in_with_downloads().await;
    let node = h
        .get_with_cookie("/api/runtimes/node/resolve?version=22", &cookie)
        .await;
    assert_eq!(node.status, StatusCode::OK, "{}", node.json);
    assert_eq!(node.json["version"], "22.11.0");
    let lts = h
        .get_with_cookie("/api/runtimes/node/resolve", &cookie)
        .await;
    assert_eq!(lts.json["version"], "24.9.0");

    let dotnet = h
        .get_with_cookie("/api/runtimes/dotnet/resolve?version=9.0", &cookie)
        .await;
    assert_eq!(dotnet.json["version"], "9.0");
    let dotnet_default = h
        .get_with_cookie("/api/runtimes/dotnet/resolve", &cookie)
        .await;
    assert_eq!(dotnet_default.json["version"], "10.0");

    let (h, cookie, _github) = signed_in_and_connected().await;
    let bun = h
        .get_with_cookie("/api/runtimes/bun/resolve", &cookie)
        .await;
    assert_eq!(bun.status, StatusCode::OK, "{}", bun.json);
    assert_eq!(bun.json["version"], support::github_stub::BUN_LATEST);
    let pinned = h
        .get_with_cookie("/api/runtimes/bun/resolve?version=1.0.0", &cookie)
        .await;
    assert_eq!(pinned.json["version"], "1.0.0");
}

#[tokio::test]
async fn each_toolchain_names_the_apps_that_run_on_it() {
    let (h, cookie) = signed_in().await;
    h.create_app("ledger", &cookie).await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.2.0").await;
    let listed = h.get_with_cookie("/api/runtimes", &cookie).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.json);
    let installed = listed.json["installed"].as_array().unwrap();
    let used_by = |kind: &str| {
        installed
            .iter()
            .find(|t| t["kind"] == kind)
            .unwrap_or_else(|| panic!("no {kind} in {installed:#?}"))["used_by"]
            .clone()
    };
    assert_eq!(used_by("node"), serde_json::json!(["ledger"]));
    assert_eq!(used_by("bun"), serde_json::json!([]));
}

async fn listed(h: &support::Harness, cookie: &str, kind: &str, version: &str) -> Option<Value> {
    h.get_with_cookie("/api/runtimes", cookie).await.json["installed"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["kind"] == kind && t["version"] == version)
        .cloned()
}

#[tokio::test]
async fn removing_an_unused_version_deletes_its_directory_and_record() {
    let (h, cookie) = signed_in().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.6").await;
    let row = listed(&h, &cookie, "bun", "1.4.6").await.unwrap();
    assert_eq!(row["in_use"], json!([]));

    let res = h
        .delete_with_cookie("/api/runtimes/bun/1.4.6", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "{}", res.text);
    let dir = h.toolchains.dir(RuntimeKind::Bun, "1.4.6");
    assert!(
        h.platform
            .calls()
            .contains(&format!("remove_tree {}", dir.display()))
    );
    assert_eq!(listed(&h, &cookie, "bun", "1.4.6").await, None);
}

#[tokio::test]
async fn removing_a_version_an_app_is_configured_with_is_refused_and_deletes_nothing() {
    let (h, cookie) = signed_in().await;
    h.create_app("ledger", &cookie).await;
    let row = listed(&h, &cookie, "node", "22.11.0").await.unwrap();
    assert_eq!(row["in_use"], json!(["In use by ledger"]));

    let res = h
        .delete_with_cookie("/api/runtimes/node/22.11.0", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.text);
    assert_eq!(res.json["error"], "In use by ledger");
    assert!(h.platform.calls_matching("remove_tree").is_empty());
    assert!(listed(&h, &cookie, "node", "22.11.0").await.is_some());
}

#[tokio::test]
async fn removing_a_version_that_is_not_installed_is_not_found() {
    let (h, cookie) = signed_in().await;
    let res = h
        .delete_with_cookie("/api/runtimes/bun/1.4.4", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.text);
    assert_eq!(res.json["error"], "Bun 1.4.4 is not installed.");
}

#[tokio::test]
async fn removing_an_invalid_version_or_unknown_runtime_is_refused_up_front() {
    let (h, cookie) = signed_in().await;
    for uri in ["/api/runtimes/bun/1.4", "/api/runtimes/bun/..%2fnode"] {
        let res = h.delete_with_cookie(uri, &cookie).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{uri}: {}", res.text);
    }
    for uri in ["/api/runtimes/static/1.0.0", "/api/runtimes/python/3.12.0"] {
        let res = h.delete_with_cookie(uri, &cookie).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{uri}: {}", res.text);
    }
    assert!(h.platform.calls_matching("remove_tree").is_empty());
}

#[tokio::test]
async fn a_write_token_cannot_remove_a_version() {
    let (h, cookie) = signed_in().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.6").await;
    let token = h.machine_token(false).await;
    let res = h
        .delete_with_bearer("/api/runtimes/bun/1.4.6", &token)
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.text);
    assert_eq!(res.json["error"], "Sign in to the panel to do that.");
    assert!(h.platform.calls_matching("remove_tree").is_empty());
    assert!(listed(&h, &cookie, "bun", "1.4.6").await.is_some());
}

#[tokio::test]
async fn removing_a_dotnet_version_removes_no_package() {
    let (h, cookie) = signed_in().await;
    h.pretend_toolchain(RuntimeKind::Dotnet, "10.0").await;
    let res = h
        .delete_with_cookie("/api/runtimes/dotnet/10.0", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "{}", res.text);
    assert_eq!(h.platform.calls_matching("remove_tree").len(), 1);
    assert!(h.platform.calls_matching("remove_packages").is_empty());
}

#[tokio::test]
async fn a_read_only_token_can_see_runtimes_but_not_install_them() {
    let (h, _cookie) = signed_in().await;
    let token = h.machine_token(true).await;
    assert_eq!(
        h.get_with_bearer("/api/runtimes", &token).await.status,
        StatusCode::OK
    );
    assert_eq!(
        h.post_with_bearer("/api/runtimes/node/22.11.0", "", &token)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
}
