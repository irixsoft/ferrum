mod support;

use axum::http::StatusCode;
use ferrum_core::runtime::RuntimeKind;
use support::{HOSTNAME, new_app_json, signed_in, signed_in_and_connected};

const NEXT_PACKAGE: &str = r#"{"scripts":{"build":"next build","start":"next start"}}"#;

#[tokio::test]
async fn detection_reads_the_tree_and_the_files_it_needs_and_nothing_else() {
    let (h, cookie, github) = signed_in_and_connected().await;
    github.serve_repo(
        "irixsoft/ledger",
        &[
            ("package.json", NEXT_PACKAGE),
            ("next.config.js", ""),
            ("bun.lockb", ""),
            ("README.md", "# no"),
            ("src/app/page.tsx", "export default () => null"),
        ],
    );

    let res = h
        .post_with_cookie(
            "/api/apps/detect",
            r#"{"repository":"irixsoft/ledger","ref":"main"}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.json);
    assert_eq!(res.json["candidates"][0]["kind"], "node");
    assert_eq!(
        res.json["candidates"][0]["commands"]["install"],
        "bun install --frozen-lockfile"
    );
    assert!(
        res.json["candidates"][0]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r.as_str().unwrap().contains("next.config.js"))
    );
    assert_eq!(
        github.contents_fetched(),
        vec!["package.json"],
        "README.md must not be fetched"
    );
}

#[tokio::test]
async fn detection_reads_ferrum_toml_and_the_dependencies_and_nothing_else() {
    let (h, cookie, github) = signed_in_and_connected().await;
    github.serve_repo(
        "irixsoft/ledger",
        &[
            (
                "package.json",
                r#"{"scripts":{"build":"next build","start":"next start","db:migrate":"drizzle-kit migrate"},"dependencies":{"drizzle-orm":"1","ioredis":"5"}}"#,
            ),
            ("bun.lock", ""),
            (".env.example", "DATABASE_URL=\nSMTP_HOST=\n"),
            ("src/env.ts", "STRIPE_KEY: z.string(),\n"),
            ("Aptfile", "ffmpeg\n"),
            ("Procfile", "web: bun run start\n"),
            (
                "ferrum.toml",
                "packages = [\"libvips42\"]\n[env]\nrequired = [\"SMTP_HOST\"]\n[env.UPLOADS_DIR]\nabout = \"Where uploads live\"\ndefault = \"{{shared}}/uploads\"\n[env.SMTP_PORT]\noptional = true\n",
            ),
        ],
    );
    let res = h
        .post_with_cookie(
            "/api/apps/detect",
            r#"{"repository":"irixsoft/ledger","ref":"main"}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.json);
    assert_eq!(
        res.json["candidates"][0]["commands"]["migrate"],
        "bun run db:migrate"
    );
    assert_eq!(res.json["wants"]["postgres"], "drizzle-orm in dependencies");
    assert_eq!(res.json["wants"]["redis"], "ioredis in dependencies");
    assert_eq!(
        res.json["manifest"]["packages"],
        serde_json::json!(["libvips42"])
    );
    assert_eq!(
        res.json["manifest"]["env"],
        serde_json::json!([
            { "key": "SMTP_HOST", "about": null, "default": null, "optional": false },
            { "key": "SMTP_PORT", "about": null, "default": null, "optional": true },
            { "key": "UPLOADS_DIR", "about": "Where uploads live", "default": "{{shared}}/uploads", "optional": false },
        ])
    );
    assert!(res.json.get("env_hints").is_none());
    assert!(res.json.get("aptfile").is_none());
    let mut fetched = github.contents_fetched();
    fetched.sort();
    assert_eq!(
        fetched,
        vec!["ferrum.toml", "package.json"],
        "example files, the Aptfile and the Procfile are never read"
    );
}

#[tokio::test]
async fn required_variables_travel_with_the_app_and_show_as_unset_keys() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    let json = new_app_json("ledger").replace(
        "\"domains\"",
        r#""env":[{"key":"STRIPE_KEY","value":"sk"}],"env_required":[{"key":"STRIPE_KEY"},{"key":"SMTP_HOST","about":"Outgoing mail server"},{"key":"SMTP_USER","optional":true}],"domains""#,
    );
    let res = h.post_with_cookie("/api/apps", &json, &cookie).await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.json);

    let got = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(
        got.json["env"],
        serde_json::json!([
            { "key": "STRIPE_KEY", "set": true, "source": "ferrum.toml", "about": null, "optional": false },
            { "key": "SMTP_HOST", "set": false, "source": "ferrum.toml", "about": "Outgoing mail server", "optional": false },
            { "key": "SMTP_USER", "set": false, "source": "ferrum.toml", "about": null, "optional": true },
        ])
    );
    let env = h.env_file("ledger");
    assert!(env.contains("STRIPE_KEY=sk\n"));
    assert!(
        !env.contains("SMTP_HOST"),
        "an unset requirement is not written: {env}"
    );

    let bad = new_app_json("other").replace(
        "\"domains\"",
        r#""env_required":[{"key":"1BAD"}],"domains""#,
    );
    let res = h.post_with_cookie("/api/apps", &bad, &cookie).await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{}", res.json);
}

#[tokio::test]
async fn a_root_directory_scopes_detection_to_a_subfolder() {
    let (h, cookie, github) = signed_in_and_connected().await;
    github.serve_repo(
        "irixsoft/ledger",
        &[
            ("apps/web/package.json", NEXT_PACKAGE),
            ("apps/web/next.config.js", ""),
            (
                "apps/api/Api.csproj",
                r#"<Project Sdk="Microsoft.NET.Sdk.Web">"#,
            ),
            ("ferrum.toml", "packages = [\"ffmpeg\"]\n"),
        ],
    );
    let res = h
        .post_with_cookie(
            "/api/apps/detect",
            r#"{"repository":"irixsoft/ledger","ref":"main","root":"apps/web"}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.json);
    let kinds: Vec<&str> = res.json["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec!["node"],
        "the csproj outside the root is not seen"
    );
    assert_eq!(github.contents_fetched(), vec!["apps/web/package.json"]);
    assert!(
        res.json["manifest"].is_null(),
        "the ferrum.toml outside the root is not read"
    );
}

#[tokio::test]
async fn a_truncated_tree_is_reported_rather_than_read_as_empty() {
    let (h, cookie, github) = signed_in_and_connected().await;
    github.serve_truncated_tree("irixsoft/huge");
    let res = h
        .post_with_cookie(
            "/api/apps/detect",
            r#"{"repository":"irixsoft/huge","ref":"main"}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.json);
    assert!(res.json["error"].as_str().unwrap().contains("too large"));
}

#[tokio::test]
async fn an_unknown_ref_is_a_404_with_the_ref_named() {
    let (h, cookie, github) = signed_in_and_connected().await;
    github.serve_repo("irixsoft/ledger", &[("package.json", "{}")]);
    let res = h
        .post_with_cookie(
            "/api/apps/detect",
            r#"{"repository":"irixsoft/ledger","ref":"missing"}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.json);
    assert!(res.json["error"].as_str().unwrap().contains("missing"));
}

#[tokio::test]
async fn detection_without_github_says_so() {
    let (h, cookie) = signed_in().await;
    let res = h
        .post_with_cookie(
            "/api/apps/detect",
            r#"{"repository":"irixsoft/ledger","ref":"main"}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE, "{}", res.json);
}

#[tokio::test]
async fn creating_an_app_provisions_it_and_returns_never_deployed() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    let res = h
        .post_with_cookie("/api/apps", &new_app_json("ledger"), &cookie)
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.json);
    assert_eq!(res.json["slug"], "ledger");
    assert!(res.json["processes"][0]["port"].as_u64().unwrap() >= 20000);
    assert_eq!(res.json["processes"][0]["kind"], "command");
    assert!(
        h.platform
            .calls()
            .iter()
            .any(|c| c.starts_with("create_system_user ferrum-ledger"))
    );

    let got = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.json["deployed"], false);
    assert_eq!(got.json["env"], serde_json::json!([]));

    let listed = h.get_with_cookie("/api/apps", &cookie).await;
    assert_eq!(listed.json.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn an_app_created_following_its_file_records_what_the_tag_s_file_states() {
    let (h, cookie, github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    github.serve_repo(
        "irixsoft/ledger",
        &[("apps/web/ferrum.toml", "runtime = \"node\"\n")],
    );
    let create = |slug: &str, follows: bool| {
        let mut json: serde_json::Value = serde_json::from_str(&new_app_json(slug)).unwrap();
        json["follow_repo_file"] = follows.into();
        json["root"] = "apps/web".into();
        json.to_string()
    };

    let res = h
        .post_with_cookie("/api/apps", &create("ledger", true), &cookie)
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.json);
    assert_eq!(
        res.json["file_record"],
        serde_json::json!({ "runtime": "node" })
    );
    let got = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(
        got.json["file_record"],
        serde_json::json!({ "runtime": "node" })
    );

    let res = h
        .post_with_cookie("/api/apps", &create("docs", false), &cookie)
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.json);
    assert!(res.json["file_record"].is_null(), "{}", res.json);
}

#[tokio::test]
async fn creating_an_app_needs_its_toolchain_installed_first() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    let res = h
        .post_with_cookie("/api/apps", &new_app_json("ledger"), &cookie)
        .await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.json);
    assert!(res.json["error"].as_str().unwrap().contains("22.11.0"));
    assert!(h.platform.calls().is_empty(), "nothing touches the host");
}

#[tokio::test]
async fn changing_the_runtime_version_needs_it_installed_first() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    h.post_with_cookie("/api/apps", &new_app_json("ledger"), &cookie)
        .await;
    let res = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"runtime_version":"24.1.0"}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.json);
    assert!(res.json["error"].as_str().unwrap().contains("24.1.0"));

    h.pretend_toolchain(RuntimeKind::Node, "24.1.0").await;
    let res = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"runtime_version":"24.1.0"}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.json);
    assert_eq!(res.json["runtime_version"], "24.1.0");
}

#[tokio::test]
async fn env_values_are_write_only() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    h.post_with_cookie("/api/apps", &new_app_json("ledger"), &cookie)
        .await;
    let res = h
        .put_with_cookie(
            "/api/apps/ledger/env",
            r#"[{"key":"SECRET","value":"hunter2"}]"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "{}", res.json);

    let got = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(got.json["env"][0]["key"], "SECRET");
    assert!(!got.text.contains("hunter2"), "{}", got.text);
    let env = h
        .platform
        .written("/var/lib/ferrum/apps/ledger/env")
        .unwrap();
    assert!(env.contains("SECRET=hunter2\n"));
    assert!(env.contains("PORT="));

    let bad = h
        .put_with_cookie(
            "/api/apps/ledger/env",
            r#"[{"key":"1BAD","value":"x"}]"#,
            &cookie,
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    let kept = h
        .put_with_cookie(
            "/api/apps/ledger/env",
            r#"[{"key":"SECRET"},{"key":"OTHER","value":"o"}]"#,
            &cookie,
        )
        .await;
    assert_eq!(kept.status, StatusCode::NO_CONTENT, "{}", kept.json);
    let env = h
        .platform
        .written("/var/lib/ferrum/apps/ledger/env")
        .unwrap();
    assert!(
        env.contains("SECRET=hunter2\n") && env.contains("OTHER=o\n"),
        "a row without a value keeps the stored one: {env}"
    );
}

#[tokio::test]
async fn updating_an_app_reprovisions_it() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    h.post_with_cookie("/api/apps", &new_app_json("ledger"), &cookie)
        .await;
    let res = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"processes":[{"name":"web","start":"bun run start","memory_mb":1024},{"name":"ws","start":"bun run ws"}],"routes":[{"path":"/","process":"web"},{"path":"/ws","process":"ws","websocket":true}]}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.json);
    assert_eq!(res.json["processes"][0]["memory_mb"], 1024);
    assert_eq!(res.json["processes"][1]["name"], "ws");
    let unit = h
        .platform
        .written("/etc/systemd/system/ferrum-app-ledger-web.service")
        .unwrap();
    assert!(unit.contains("MemoryMax=1024M"));
    assert!(
        h.platform
            .written("/etc/systemd/system/ferrum-app-ledger-ws.service")
            .is_some()
    );
    let vhost = h
        .platform
        .written("/etc/nginx/conf.d/ferrum-ledger.conf")
        .unwrap();
    assert!(vhost.contains("location /ws {"));

    let bad = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"processes":[{"name":"web","start":"bun run start","memory_mb":1}]}"#,
            &cookie,
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn deleting_requires_the_name_typed_back() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    h.post_with_cookie("/api/apps", &new_app_json("ledger"), &cookie)
        .await;

    assert_eq!(
        h.delete_json_with_cookie("/api/apps/ledger", r#"{"name":"wrong"}"#, &cookie)
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        h.delete_json_with_cookie("/api/apps/ledger", r#"{"name":"ledger"}"#, &cookie)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert!(
        h.platform
            .calls()
            .contains(&"remove_system_user ferrum-ledger".to_string())
    );
    assert_eq!(
        h.get_with_cookie("/api/apps/ledger", &cookie).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_bad_package_name_is_refused_before_anything_touches_the_host() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    let mut body: serde_json::Value = serde_json::from_str(&new_app_json("ledger")).unwrap();
    body["packages"] = serde_json::json!(["ffmpeg", "libvips; rm -rf /"]);
    let res = h
        .post_with_cookie("/api/apps", &body.to_string(), &cookie)
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{}", res.json);
    assert!(
        res.json["error"]
            .as_str()
            .unwrap()
            .contains("libvips; rm -rf /")
    );
    assert!(h.platform.calls().is_empty());
}

#[tokio::test]
async fn packages_are_installed_before_the_app_exists() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    let mut body: serde_json::Value = serde_json::from_str(&new_app_json("ledger")).unwrap();
    body["packages"] = serde_json::json!(["ffmpeg"]);
    let res = h
        .post_with_cookie("/api/apps", &body.to_string(), &cookie)
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.json);
    assert_eq!(res.json["packages"], serde_json::json!(["ffmpeg"]));
    let calls = h.platform.calls();
    let install = calls
        .iter()
        .position(|c| c == "install_packages ffmpeg")
        .unwrap();
    let user = calls
        .iter()
        .position(|c| c.starts_with("create_system_user"))
        .unwrap();
    assert!(install < user, "{calls:#?}");
}

#[tokio::test]
async fn a_host_that_refuses_the_vhost_leaves_no_app_behind() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    h.platform.fail_next("nginx_test");
    let res = h
        .post_with_cookie("/api/apps", &new_app_json("ledger"), &cookie)
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{}", res.json);
    assert!(res.json["error"].as_str().unwrap().contains("nginx"));
    assert_eq!(
        h.get_with_cookie("/api/apps/ledger", &cookie).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_duplicate_slug_is_a_conflict() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    h.post_with_cookie("/api/apps", &new_app_json("ledger"), &cookie)
        .await;
    let mut body: serde_json::Value = serde_json::from_str(&new_app_json("ledger")).unwrap();
    body["domains"] = serde_json::json!(["other.example.com"]);
    let res = h
        .post_with_cookie("/api/apps", &body.to_string(), &cookie)
        .await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.json);
}

#[tokio::test]
async fn a_package_the_host_had_stays_and_a_shared_one_goes_with_its_last_app() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.platform.answer_installed(&["curl"]);
    let mut ledger: serde_json::Value = serde_json::from_str(&new_app_json("ledger")).unwrap();
    ledger["packages"] = serde_json::json!(["ffmpeg", "curl"]);
    h.create_app_from(&ledger.to_string(), &cookie).await;
    let mut billing: serde_json::Value = serde_json::from_str(&new_app_json("billing")).unwrap();
    billing["packages"] = serde_json::json!(["ffmpeg"]);
    h.create_app_from(&billing.to_string(), &cookie).await;

    let res = h
        .get_with_cookie("/api/apps/ledger/packages", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.json);
    assert_eq!(
        res.json,
        serde_json::json!({
            "removable": [],
            "kept": [{"name": "ffmpeg", "by": "billing"}],
            "preexisting": ["curl"],
        })
    );

    let res = h
        .delete_json_with_cookie(
            "/api/apps/ledger",
            r#"{"name":"ledger","uninstall":true}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "{}", res.json);
    assert!(h.platform.calls_matching("remove_packages").is_empty());

    let res = h
        .delete_json_with_cookie(
            "/api/apps/billing",
            r#"{"name":"billing","uninstall":true}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "{}", res.json);
    assert_eq!(
        h.platform.calls_matching("remove_packages"),
        vec!["remove_packages ffmpeg"]
    );
}

#[tokio::test]
async fn a_package_dropped_on_save_is_uninstalled_and_a_delete_without_the_choice_removes_none() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    let mut body: serde_json::Value = serde_json::from_str(&new_app_json("ledger")).unwrap();
    body["packages"] = serde_json::json!(["ffmpeg", "libvips42"]);
    h.create_app_from(&body.to_string(), &cookie).await;

    let res = h
        .patch_with_cookie("/api/apps/ledger", r#"{"packages":["ffmpeg"]}"#, &cookie)
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.json);
    assert_eq!(res.json["packages"], serde_json::json!(["ffmpeg"]));
    assert_eq!(
        h.platform.calls_matching("remove_packages"),
        vec!["remove_packages libvips42"]
    );

    let res = h
        .delete_json_with_cookie("/api/apps/ledger", r#"{"name":"ledger"}"#, &cookie)
        .await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "{}", res.json);
    assert_eq!(h.platform.calls_matching("remove_packages").len(), 1);
}

#[tokio::test]
async fn a_read_only_token_can_list_apps_and_nothing_else() {
    let (h, _cookie, _github) = signed_in_and_connected().await;
    let token = h.machine_token(true).await;
    assert_eq!(
        h.get_with_bearer("/api/apps", &token).await.status,
        StatusCode::OK
    );
    assert_eq!(
        h.post_with_bearer("/api/apps", &new_app_json("x"), &token)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_name_serves_a_process_or_redirects_and_the_site_follows_each_change() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    let mut body: serde_json::Value = serde_json::from_str(&new_app_json("ledger")).unwrap();
    body["processes"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({ "name": "admin", "start": "bun run admin" }));
    let created = h
        .post_with_cookie("/api/apps", &body.to_string(), &cookie)
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json);
    assert_eq!(
        created.json["domains"],
        serde_json::json!([{ "domain": "ledger.example.com", "job": "serve", "target": "web", "primary": true, "wildcard": false, "dns_provider_id": null }]),
        "a bare string is a served name, and the first is primary"
    );
    let admin_port = created.json["processes"][1]["port"].as_u64().unwrap();
    let site = || {
        h.platform
            .written("/etc/nginx/conf.d/ferrum-ledger.conf")
            .unwrap()
    };

    let added = h
        .post_with_cookie(
            "/api/apps/ledger/domains",
            r#"{"domain":"admin.ledger.example.com","target":"admin"}"#,
            &cookie,
        )
        .await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.json);
    let v = site();
    let admin = &v[v.find("server_name admin.ledger.example.com;").unwrap()..];
    assert!(admin.contains(&format!("proxy_pass http://127.0.0.1:{admin_port};")));

    let redirect = h
        .post_with_cookie(
            "/api/apps/ledger/domains",
            r#"{"domain":"www.ledger.example.com","job":"redirect","target":"ledger.example.com"}"#,
            &cookie,
        )
        .await;
    assert_eq!(redirect.status, StatusCode::OK, "{}", redirect.json);
    assert!(site().contains("return 301 $scheme://ledger.example.com$request_uri;"));

    let loop_back = h
        .post_with_cookie(
            "/api/apps/ledger/domains",
            r#"{"domain":"old.ledger.example.com","job":"redirect","target":"www.ledger.example.com"}"#,
            &cookie,
        )
        .await;
    assert_eq!(
        loop_back.status,
        StatusCode::BAD_REQUEST,
        "{}",
        loop_back.json
    );

    let moved = h
        .patch_with_cookie(
            "/api/apps/ledger/domains/admin.ledger.example.com",
            r#"{"primary":true}"#,
            &cookie,
        )
        .await;
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.json);
    assert_eq!(
        moved.json["domains"][0]["domain"],
        "admin.ledger.example.com"
    );
    assert_eq!(moved.json["domains"][0]["primary"], true);
    assert_eq!(moved.json["domains"][1]["primary"], false);

    let primary_gone = h
        .delete_with_cookie("/api/apps/ledger/domains/admin.ledger.example.com", &cookie)
        .await;
    assert_eq!(
        primary_gone.status,
        StatusCode::BAD_REQUEST,
        "{}",
        primary_gone.json
    );
    let target_gone = h
        .delete_with_cookie("/api/apps/ledger/domains/ledger.example.com", &cookie)
        .await;
    assert_eq!(
        target_gone.status,
        StatusCode::BAD_REQUEST,
        "www still redirects to it: {}",
        target_gone.json
    );
    let removed = h
        .delete_with_cookie("/api/apps/ledger/domains/www.ledger.example.com", &cookie)
        .await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.json);
    assert!(!site().contains("www.ledger.example.com"));
    assert_eq!(
        h.delete_with_cookie("/api/apps/ledger/domains/nope.example.com", &cookie)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_panel_s_own_hostname_is_refused_to_an_app() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Node, "22.11.0").await;
    let mut body: serde_json::Value = serde_json::from_str(&new_app_json("ledger")).unwrap();
    body["domains"] = serde_json::json!([HOSTNAME]);
    let refused = h
        .post_with_cookie("/api/apps", &body.to_string(), &cookie)
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.json);
    assert_eq!(refused.json["error"], "That is the panel's own hostname.");

    h.create_app("ledger", &cookie).await;
    let site = h
        .platform
        .written("/etc/nginx/conf.d/ferrum-ledger.conf")
        .unwrap();
    let added = h
        .post_with_cookie(
            "/api/apps/ledger/domains",
            &serde_json::json!({ "domain": HOSTNAME.to_uppercase() }).to_string(),
            &cookie,
        )
        .await;
    assert_eq!(added.status, StatusCode::BAD_REQUEST, "{}", added.json);
    assert_eq!(added.json["error"], "That is the panel's own hostname.");
    assert_eq!(
        h.platform
            .written("/etc/nginx/conf.d/ferrum-ledger.conf")
            .unwrap(),
        site
    );
}

#[tokio::test]
async fn a_locked_package_list_is_refused_before_anything_installs() {
    let (h, cookie, github) = signed_in_and_connected().await;
    github.serve_repo(
        "irixsoft/ledger",
        &[("ferrum.toml", "packages = [\"ffmpeg\"]\n")],
    );
    let mut body: serde_json::Value = serde_json::from_str(&new_app_json("ledger")).unwrap();
    body["follow_repo_file"] = true.into();
    body["packages"] = serde_json::json!(["ffmpeg"]);
    h.create_app_from(&body.to_string(), &cookie).await;
    let installs_before = h.platform.calls_matching("install_packages").len();

    let expected = "ferrum.toml sets the packages for this app. Change it in the repo, or turn off Follow the repo's file.";
    let res = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"packages":["ffmpeg","libvips42"]}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.json);
    assert_eq!(res.json["error"], expected);

    let token = h.machine_token(false).await;
    let via_token = h
        .send(
            axum::http::Request::builder()
                .method("PATCH")
                .uri("/api/apps/ledger")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
                .body(axum::body::Body::from(
                    r#"{"packages":["ffmpeg","libvips42"]}"#,
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(via_token.status, StatusCode::CONFLICT, "{}", via_token.json);
    assert_eq!(via_token.json["error"], expected);
    assert_eq!(
        h.platform.calls_matching("install_packages").len(),
        installs_before,
        "a refused change touches nothing on the host"
    );
    let stored = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(stored.json["packages"], serde_json::json!(["ffmpeg"]));
}

#[tokio::test]
async fn an_invalid_package_in_an_update_refuses_before_installing_any_sibling() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.create_app("ledger", &cookie).await;
    let before = h.platform.calls_matching("install_packages").len();

    let res = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"packages":["ffmpeg","bad!"]}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{}", res.json);
    assert_eq!(
        h.platform.calls_matching("install_packages").len(),
        before,
        "no package is installed when another name in the list is invalid"
    );
}

#[tokio::test]
async fn apps_need_a_session() {
    let (h, _cookie, _github) = signed_in_and_connected().await;
    assert_eq!(h.get("/api/apps").await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        h.post("/api/apps/detect", "{}").await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn detecting_an_invalid_repository_ref_or_root_is_refused_up_front() {
    let (h, cookie, github) = signed_in_and_connected().await;
    let before = github.mint_calls();
    for body in [
        r#"{"repository":"../..","ref":"main"}"#,
        r#"{"repository":"irixsoft/..","ref":"main"}"#,
        r#"{"repository":"irixsoft/ledger","ref":"--upload-pack=id"}"#,
        r#"{"repository":"irixsoft/ledger","ref":"main?x=1"}"#,
        r#"{"repository":"irixsoft/ledger","ref":"main","root":"../secret"}"#,
        r#"{"repository":"irixsoft/ledger","ref":"main","root":"apps/web\nUser=root"}"#,
    ] {
        let res = h.post_with_cookie("/api/apps/detect", body, &cookie).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{body}: {}", res.text);
    }
    assert_eq!(github.mint_calls(), before);
}
