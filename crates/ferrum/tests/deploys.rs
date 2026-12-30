mod support;

use axum::http::StatusCode;
use ferrum_core::apps;
use ferrum_core::github::webhook;
use ferrum_core::runtime::RuntimeKind;
use ferrum_platform::Exit;
use serde_json::{Value, json};
use support::github_stub::{HEAD_MESSAGE, HEAD_SHA, repo_id};
use support::{
    Harness, StubHealth, WEBHOOK_SECRET, new_app_json, push_payload, push_payload_from, signed_in,
    signed_in_and_connected, static_app_json,
};

async fn wait_for_state(h: &Harness, id: &str, cookie: &str, state: &str) -> Value {
    for _ in 0..600 {
        let res = h
            .get_with_cookie(&format!("/api/deploys/{id}"), cookie)
            .await;
        if res.json["state"] == state {
            return res.json;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("deploy {id} never reached {state}");
}

#[tokio::test]
async fn a_manual_deploy_resolves_the_branch_head_runs_and_streams_its_log() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.create_app("ledger", &cookie).await;
    let health = StubHealth::start(200).await;
    h.force_port("ledger", health.port).await;
    h.platform
        .script_run("bun run build", &["Compiled"], Exit::Code(0));
    h.platform.set_active("ferrum-app-ledger-web");

    let res = h
        .post_with_cookie("/api/apps/ledger/deploys", "", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    assert_eq!(res.json["commit_sha"], HEAD_SHA);
    assert_eq!(res.json["commit_message"], HEAD_MESSAGE);
    assert_eq!(res.json["author"], "saeed");
    assert_eq!(res.json["trigger"], "manual");
    assert_eq!(res.json["git_ref"], "main");
    assert_eq!(res.json["app_slug"], "ledger");
    let id = res.json["id"].as_str().unwrap().to_string();

    let done = h.wait_for_deploy(&id, &cookie).await;
    assert_eq!(done["outcome"], "Live", "{done}");
    assert!(done["state"].is_null());
    assert_eq!(done["steps"].as_array().unwrap().len(), 12);
    assert_eq!(done["steps"][4]["status"], "done");
    assert!(done["duration_secs"].is_number());
    assert!(health.hits() >= 1);

    let log = h
        .stream_with_cookie(&format!("/api/deploys/{id}/log"), &cookie)
        .await;
    assert_eq!(log.status, StatusCode::OK);
    assert!(
        log.header("content-type")
            .unwrap()
            .starts_with("text/event-stream"),
        "{:?}",
        log.headers
    );
    assert!(log.text.contains("→ Building"), "{}", log.text);
    assert!(log.text.contains("Compiled"), "{}", log.text);
    assert!(log.text.contains("event: done"), "{}", log.text);
    assert!(log.text.contains("\"outcome\":\"Live\""), "{}", log.text);
    assert!(
        !log.text.contains("ghs_"),
        "the installation token must never reach the log"
    );

    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(app.json["deployed"], true);
    assert_eq!(app.json["status"], "live");
    assert_eq!(app.json["current_release"]["commit_sha"], HEAD_SHA);
    assert_eq!(app.json["current_release"]["current"], true);
    let listed = h.get_with_cookie("/api/apps", &cookie).await;
    assert_eq!(listed.json[0]["status"], "live");

    let releases = h
        .get_with_cookie("/api/apps/ledger/releases", &cookie)
        .await;
    assert_eq!(releases.json.as_array().unwrap().len(), 1);
    assert_eq!(releases.json[0]["current"], true);
    let all = h.get_with_cookie("/api/deploys", &cookie).await;
    assert_eq!(all.json[0]["id"], id);
    let running = h.get_with_cookie("/api/deploys?running=1", &cookie).await;
    assert!(running.json.is_null());
}

#[tokio::test]
async fn an_app_says_it_has_never_gone_live_until_a_deploy_does() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.create_app("ledger", &cookie).await;
    let health = StubHealth::start(200).await;
    h.force_port("ledger", health.port).await;
    h.platform.set_active("ferrum-app-ledger-web");

    let fresh = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(fresh.json["status"], "new");
    assert_eq!(fresh.json["never_live"], true);

    async fn build(h: &Harness, cookie: &str, lines: &[&str], exit: Exit) -> Value {
        h.platform.script_run("bun run build", lines, exit);
        let res = h
            .post_with_cookie("/api/apps/ledger/deploys", "", cookie)
            .await;
        let id = res.json["id"].as_str().unwrap();
        h.wait_for_deploy(id, cookie).await["outcome"].clone()
    }
    assert_eq!(
        build(&h, &cookie, &["Type error in app.ts"], Exit::Code(1)).await,
        "Failed"
    );

    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(app.json["status"], "failed");
    assert_eq!(app.json["never_live"], true);
    assert!(app.json["current_release_id"].is_null());
    let listed = h.get_with_cookie("/api/apps", &cookie).await;
    assert_eq!(listed.json[0]["never_live"], true);
    let refused = h
        .post_with_cookie("/api/apps/ledger/restart", "", &cookie)
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(
        refused.json["error"],
        "ledger has not been deployed yet; there is nothing to restart."
    );

    assert_eq!(
        build(&h, &cookie, &["Compiled"], Exit::Code(0)).await,
        "Live"
    );
    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(app.json["status"], "live");
    assert_eq!(app.json["never_live"], false);

    assert_eq!(
        build(&h, &cookie, &["Type error in app.ts"], Exit::Code(1)).await,
        "Failed"
    );
    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(
        app.json["status"], "live",
        "the old release keeps serving: {}",
        app.json
    );
    assert_eq!(app.json["never_live"], false);
    assert_eq!(
        h.post_with_cookie("/api/apps/ledger/restart", "", &cookie)
            .await
            .status,
        StatusCode::ACCEPTED
    );
}

#[tokio::test]
async fn a_manual_deploy_builds_the_apps_tag_or_the_ref_named() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    let json = static_app_json("docs").replace("\"git_ref\":\"main\"", "\"git_ref\":\"v1.4.0\"");
    assert!(json.contains("v1.4.0"));
    h.create_app_from(&json, &cookie).await;
    let res = h
        .post_with_cookie("/api/apps/docs/deploys", "{}", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    assert_eq!(res.json["git_ref"], "v1.4.0");
    assert!(res.json["commit_sha"].as_str().unwrap().starts_with("140"));
    let id = res.json["id"].as_str().unwrap();
    assert_eq!(h.wait_for_deploy(id, &cookie).await["outcome"], "Live");
    assert!(
        h.platform
            .calls()
            .iter()
            .any(|c| c.starts_with("git_clone https://github.com/irixsoft/ledger.git v1.4.0 ")),
        "{:#?}",
        h.platform.calls()
    );
    let explicit = h
        .post_with_cookie("/api/apps/docs/deploys", r#"{"ref":"v1.3.0"}"#, &cookie)
        .await;
    assert_eq!(explicit.status, StatusCode::ACCEPTED, "{}", explicit.json);
    assert_eq!(explicit.json["git_ref"], "v1.3.0");
    let missing = h
        .post_with_cookie("/api/apps/docs/deploys", r#"{"ref":"missing"}"#, &cookie)
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.json);
}

#[tokio::test]
async fn a_pushed_tag_deploys_and_a_branch_push_or_a_deleted_tag_does_not() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.create_app_from(&static_app_json("ledger"), &cookie).await;
    let body = push_payload(
        "irixsoft/ledger",
        "refs/tags/v2.0.0",
        "a3f9c2d4e81b06f5c9a2",
    );
    let sig = webhook::sign(WEBHOOK_SECRET, &body);
    let res = h.webhook("push", "d-1", &sig, &body).await;
    assert_eq!(res.status, StatusCode::NO_CONTENT);
    let deploys = h.get_with_cookie("/api/apps/ledger/deploys", &cookie).await;
    assert_eq!(deploys.json[0]["trigger"], "webhook");
    assert_eq!(deploys.json[0]["git_ref"], "v2.0.0");
    let id = deploys.json[0]["id"].as_str().unwrap();
    assert_eq!(h.wait_for_deploy(id, &cookie).await["outcome"], "Live");
    assert!(
        h.platform
            .calls()
            .iter()
            .any(|c| c.starts_with("git_clone https://github.com/irixsoft/ledger.git v2.0.0 ")),
        "the tag is cloned and resolved, not the pushed object: {:#?}",
        h.platform.calls()
    );
    assert_eq!(
        h.get_with_cookie("/api/apps/ledger", &cookie).await.json["git_ref"],
        "v2.0.0",
        "the pushed tag becomes the app's tag"
    );

    for (delivery, git_ref, sha) in [
        ("d-2", "refs/heads/main", "ffff"),
        (
            "d-3",
            "refs/tags/v2.0.0",
            "0000000000000000000000000000000000000000",
        ),
    ] {
        let other = push_payload("irixsoft/ledger", git_ref, sha);
        let res = h
            .webhook(
                "push",
                delivery,
                &webhook::sign(WEBHOOK_SECRET, &other),
                &other,
            )
            .await;
        assert_eq!(res.status, StatusCode::NO_CONTENT);
    }
    let again = h.webhook("push", "d-1", &sig, &body).await;
    assert_eq!(
        again.status,
        StatusCode::NO_CONTENT,
        "a redelivery is acknowledged"
    );
    assert_eq!(
        h.get_with_cookie("/api/apps/ledger/deploys", &cookie)
            .await
            .json
            .as_array()
            .unwrap()
            .len(),
        1,
        "neither the branch, the deleted tag nor the redelivery deploys"
    );
}

#[tokio::test]
async fn a_tag_pushed_after_a_rename_deploys_and_the_app_takes_the_new_name() {
    let (h, cookie, github) = signed_in_and_connected().await;
    h.create_app_from(&static_app_json("ledger"), &cookie).await;
    github.rename("irixsoft/ledger", "irixsoft/ledger-old");

    let id = repo_id("irixsoft/ledger");
    let body = push_payload_from(id, "irixsoft/ledger-old", "refs/tags/v2.0.0", "a3f9");
    let sig = webhook::sign(WEBHOOK_SECRET, &body);
    h.webhook("push", "d-1", &sig, &body).await;

    let deploys = h.get_with_cookie("/api/apps/ledger/deploys", &cookie).await;
    assert_eq!(deploys.json[0]["git_ref"], "v2.0.0", "{}", deploys.json);
    let deploy = deploys.json[0]["id"].as_str().unwrap();
    assert_eq!(h.wait_for_deploy(deploy, &cookie).await["outcome"], "Live");
    assert_eq!(
        h.get_with_cookie("/api/apps/ledger", &cookie).await.json["repository"],
        "irixsoft/ledger-old"
    );
}

#[tokio::test]
async fn a_new_repository_under_the_old_name_never_reaches_the_renamed_ones_app() {
    let (h, cookie, github) = signed_in_and_connected().await;
    h.create_app_from(&static_app_json("ledger"), &cookie).await;
    github.rename("irixsoft/ledger", "irixsoft/ledger-old");
    let retaken = github.retake("irixsoft/ledger");
    h.create_app_from(&static_app_json("fresh"), &cookie).await;

    let body = push_payload_from(retaken, "irixsoft/ledger", "refs/tags/v2.0.0", "a3f9");
    let sig = webhook::sign(WEBHOOK_SECRET, &body);
    h.webhook("push", "d-1", &sig, &body).await;
    let fresh = h.get_with_cookie("/api/apps/fresh/deploys", &cookie).await;
    assert_eq!(fresh.json[0]["git_ref"], "v2.0.0", "{}", fresh.json);
    let old = h.get_with_cookie("/api/apps/ledger/deploys", &cookie).await;
    assert_eq!(old.json, json!([]), "the renamed one's app deploys nothing");

    let manual = h
        .post_with_cookie("/api/apps/ledger/deploys", r#"{"ref":"v1.4.0"}"#, &cookie)
        .await;
    let deploy = manual.json["id"].as_str().unwrap();
    assert_eq!(h.wait_for_deploy(deploy, &cookie).await["outcome"], "Live");
    let clone = "git_clone https://github.com/irixsoft/ledger-old.git v1.4.0 ";
    let calls = h.platform.calls();
    assert!(calls.iter().any(|c| c.starts_with(clone)), "{calls:#?}");
}

#[tokio::test]
async fn a_manual_deploy_still_works_after_the_github_account_itself_is_renamed() {
    let (h, cookie, github) = signed_in_and_connected().await;
    h.create_app_from(&static_app_json("ledger"), &cookie).await;
    github.rename("irixsoft/ledger", "irixsoft-hq/ledger");
    h.github_api.follow_all(&h.db).await.unwrap();

    let manual = h
        .post_with_cookie("/api/apps/ledger/deploys", r#"{"ref":"v1.4.0"}"#, &cookie)
        .await;
    assert_eq!(manual.status, StatusCode::ACCEPTED, "{}", manual.json);
    let deploy = manual.json["id"].as_str().unwrap();
    assert_eq!(h.wait_for_deploy(deploy, &cookie).await["outcome"], "Live");
}

#[tokio::test]
async fn a_private_repository_moved_to_another_connected_account_still_deploys() {
    let (h, cookie, github) = signed_in_and_connected().await;
    h.connect_org_github().await;
    h.create_app_from(&static_app_json("ledger"), &cookie).await;
    github.rename("irixsoft/ledger", "acme/ledger");

    let manual = h
        .post_with_cookie("/api/apps/ledger/deploys", r#"{"ref":"v1.4.0"}"#, &cookie)
        .await;
    assert_eq!(manual.status, StatusCode::ACCEPTED, "{}", manual.json);
    let deploy = manual.json["id"].as_str().unwrap();
    assert_eq!(h.wait_for_deploy(deploy, &cookie).await["outcome"], "Live");
    let clone = "git_clone https://github.com/acme/ledger.git v1.4.0 ";
    let calls = h.platform.calls();
    assert!(calls.iter().any(|c| c.starts_with(clone)), "{calls:#?}");
}

#[tokio::test]
async fn an_app_from_before_ids_were_kept_gets_its_id_and_current_name_at_start() {
    let (h, _cookie, github) = signed_in_and_connected().await;
    let new = serde_json::from_str(&static_app_json("ledger")).unwrap();
    let app = apps::create(&h.db, new).await.unwrap();
    assert_eq!(app.repository_id, None);
    github.rename("irixsoft/ledger", "irixsoft/ledger-old");

    h.github_api.follow_all(&h.db).await.unwrap();

    let app = apps::by_slug(&h.db, "ledger").await.unwrap().unwrap();
    assert_eq!(app.repository, "irixsoft/ledger-old");
    assert_eq!(app.repository_id, Some(repo_id("irixsoft/ledger")));
}

#[tokio::test]
async fn rollback_repoints_without_a_build_and_offers_the_snapshot_choice() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.platform.set_postgres_major(18);
    let json = static_app_json("docs").replace(
        "\"build\":\"bun run build\"",
        "\"build\":\"bun run build\",\"migrate\":\"bun run db:migrate\"",
    );
    h.create_app_from(&json, &cookie).await;
    let db = h
        .post_with_cookie(
            "/api/databases",
            r#"{"name":"docs_prod","app_slug":"docs"}"#,
            &cookie,
        )
        .await;
    assert_eq!(db.status, StatusCode::CREATED, "{}", db.json);

    let first = h
        .post_with_cookie("/api/apps/docs/deploys", r#"{"ref":"v1.0.0"}"#, &cookie)
        .await;
    let first_id = first.json["id"].as_str().unwrap().to_string();
    assert_eq!(
        h.wait_for_deploy(&first_id, &cookie).await["outcome"],
        "Live"
    );
    let second = h
        .post_with_cookie("/api/apps/docs/deploys", r#"{"ref":"v2.0.0"}"#, &cookie)
        .await;
    let second_id = second.json["id"].as_str().unwrap().to_string();
    let second = h.wait_for_deploy(&second_id, &cookie).await;
    assert_eq!(second["outcome"], "Live", "{second}");
    assert_eq!(second["snapshots"].as_array().unwrap().len(), 1);
    let snapshot_id = second["snapshots"][0]["id"].as_str().unwrap().to_string();

    let releases = h.get_with_cookie("/api/apps/docs/releases", &cookie).await;
    let list = releases.json.as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["current"], true, "newest first");
    let first_release = list[1]["id"].as_str().unwrap().to_string();

    let before = h.platform.calls().len();
    let res = h
        .post_with_cookie(
            "/api/apps/docs/rollback",
            &format!(r#"{{"release_id":"{first_release}","restore_deploy_id":"{second_id}"}}"#),
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    assert_eq!(res.json["trigger"], "rollback");
    let done = h
        .wait_for_deploy(res.json["id"].as_str().unwrap(), &cookie)
        .await;
    assert_eq!(done["outcome"], "Live", "{done}");
    let calls: Vec<String> = h.platform.calls().into_iter().skip(before).collect();
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("run_scoped") || c.starts_with("git_clone")),
        "{calls:#?}"
    );
    let restore = calls
        .iter()
        .position(|c| c.starts_with("postgres_restore_as docs_prod docs_prod"))
        .unwrap();
    let swap = calls
        .iter()
        .position(|c| c.starts_with("symlink_swap") && c.ends_with("/current"))
        .unwrap();
    assert!(restore < swap, "{calls:#?}");
    let app = h.get_with_cookie("/api/apps/docs", &cookie).await;
    assert_eq!(app.json["current_release"]["id"], first_release);

    let unknown = h
        .post_with_cookie(
            "/api/apps/docs/rollback",
            r#"{"release_id":"nope"}"#,
            &cookie,
        )
        .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);

    let restored = h
        .post_with_cookie(
            &format!("/api/snapshots/{snapshot_id}/restore"),
            "",
            &cookie,
        )
        .await;
    assert_eq!(restored.status, StatusCode::NO_CONTENT, "{}", restored.json);
    assert_eq!(
        h.platform
            .calls_matching("postgres_restore_as docs_prod docs_prod")
            .len(),
        2
    );
}

#[tokio::test]
async fn a_read_only_token_can_watch_but_not_deploy() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.create_app_from(&static_app_json("docs"), &cookie).await;
    let token = h.machine_token(true).await;
    for uri in [
        "/api/deploys",
        "/api/apps/docs/deploys",
        "/api/apps/docs/releases",
    ] {
        assert_eq!(
            h.get_with_bearer(uri, &token).await.status,
            StatusCode::OK,
            "{uri}"
        );
    }
    assert_eq!(
        h.post_with_bearer("/api/apps/docs/deploys", "{}", &token)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.post_with_bearer("/api/apps/docs/rollback", r#"{"release_id":"x"}"#, &token)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn cancelling_a_queued_deploy_removes_it_and_a_running_one_is_refused() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.create_app_from(&static_app_json("a"), &cookie).await;
    h.create_app_from(&static_app_json("b"), &cookie).await;
    let gate = h.platform.gate("bun run build");

    let first = h.post_with_cookie("/api/apps/a/deploys", "", &cookie).await;
    let first_id = first.json["id"].as_str().unwrap().to_string();
    wait_for_state(&h, &first_id, &cookie, "Building").await;
    let second = h.post_with_cookie("/api/apps/b/deploys", "", &cookie).await;
    assert_eq!(second.json["state"], "Queued");
    assert_eq!(second.json["queue_position"], 1);
    let second_id = second.json["id"].as_str().unwrap().to_string();

    let running = h.get_with_cookie("/api/deploys?running=1", &cookie).await;
    assert_eq!(running.json["id"], first_id);
    assert_eq!(
        h.get_with_cookie("/api/apps/a", &cookie).await.json["status"],
        "building"
    );

    let refused = h
        .post_with_cookie(&format!("/api/deploys/{first_id}/cancel"), "", &cookie)
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    let cancelled = h
        .post_with_cookie(&format!("/api/deploys/{second_id}/cancel"), "", &cookie)
        .await;
    assert_eq!(cancelled.status, StatusCode::NO_CONTENT);
    assert_eq!(
        h.get_with_cookie(&format!("/api/deploys/{second_id}"), &cookie)
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    gate.open();
    assert_eq!(
        h.wait_for_deploy(&first_id, &cookie).await["outcome"],
        "Live"
    );
    assert!(
        !h.platform
            .calls()
            .iter()
            .any(|c| c.starts_with("git_clone") && c.contains("/apps/b/")),
        "the cancelled deploy must never run"
    );
}

#[tokio::test]
async fn a_deploy_needs_github_and_says_so() {
    let (h, cookie) = signed_in().await;
    h.create_app_from(&static_app_json("docs"), &cookie).await;
    let res = h
        .post_with_cookie("/api/apps/docs/deploys", "", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE, "{}", res.json);
    assert!(res.json["error"].as_str().unwrap().contains("GitHub"));
    assert_eq!(
        h.post_with_cookie("/api/apps/nope/deploys", "", &cookie)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

/// A folder app on Bun 1.4.4 that follows its file, with Bun 1.4.2 installed beside it.
async fn following_bun_app(h: &Harness, cookie: &str) {
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.4").await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.2").await;
    let mut json: Value = serde_json::from_str(&static_app_json("ledger")).unwrap();
    json["follow_repo_file"] = true.into();
    json["runtime"] = "bun".into();
    json["toolchain"] = "bun".into();
    json["runtime_version"] = "1.4.4".into();
    h.create_app_from(&json.to_string(), cookie).await;
}

async fn deploy_ledger(h: &Harness, cookie: &str) -> (String, Value) {
    let res = h
        .post_with_cookie("/api/apps/ledger/deploys", "", cookie)
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    let id = res.json["id"].as_str().unwrap().to_string();
    let done = h.wait_for_deploy(&id, cookie).await;
    (id, done["outcome"].clone())
}

async fn file_record(h: &Harness, cookie: &str) -> Value {
    h.get_with_cookie("/api/apps/ledger", cookie).await.json["file_record"].clone()
}

#[tokio::test]
async fn a_deploy_records_what_its_file_stated_and_a_failed_one_puts_the_previous_record_back() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    following_bun_app(&h, &cookie).await;
    h.platform
        .serve_clone(&[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.4.2\"\n")]);

    let (id, outcome) = deploy_ledger(&h, &cookie).await;
    assert_eq!(outcome, "Live");
    let stated = json!({ "runtime": "bun", "version": "1.4.2" });
    assert_eq!(file_record(&h, &cookie).await, stated);
    let log = h
        .stream_with_cookie(&format!("/api/deploys/{id}/log"), &cookie)
        .await;
    assert!(
        log.text
            .contains("Runtime: Bun 1.4.4 → 1.4.2, from ferrum.toml"),
        "{}",
        log.text
    );

    h.platform.serve_clone(&[(
        "ferrum.toml",
        "runtime = \"bun\"\nversion = \"1.4.2\"\ninstall = \"bun install\"\n",
    )]);
    h.platform
        .script_run("bun run build", &["Type error"], Exit::Code(1));
    let (id, outcome) = deploy_ledger(&h, &cookie).await;
    assert_eq!(outcome, "Failed");
    assert_eq!(file_record(&h, &cookie).await, stated);
    let log = h
        .stream_with_cookie(&format!("/api/deploys/{id}/log"), &cookie)
        .await;
    assert!(
        !log.text.contains("Runtime:"),
        "the runtime did not change: {}",
        log.text
    );
}

#[tokio::test]
async fn a_tag_without_a_file_records_nothing_stated_and_keeps_every_field() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    following_bun_app(&h, &cookie).await;
    let stated = json!({ "runtime": "bun", "version": "1.4.2" });
    h.platform
        .serve_clone(&[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.4.2\"\n")]);
    assert_eq!(deploy_ledger(&h, &cookie).await.1, "Live");
    let before = h.get_with_cookie("/api/apps/ledger", &cookie).await.json;

    h.platform.serve_clone(&[]);
    assert_eq!(deploy_ledger(&h, &cookie).await.1, "Live");
    let after = h.get_with_cookie("/api/apps/ledger", &cookie).await.json;
    assert_eq!(after["file_record"], json!({}));
    for field in [
        "runtime",
        "toolchain",
        "runtime_version",
        "commands",
        "routes",
    ] {
        assert_eq!(after[field], before[field], "{field}");
    }
    assert_eq!(after["processes"], before["processes"]);

    h.platform
        .serve_clone(&[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.4.2\"\n")]);
    assert_eq!(deploy_ledger(&h, &cookie).await.1, "Live");
    assert_eq!(file_record(&h, &cookie).await, stated);
    h.platform.serve_clone(&[]);
    h.platform
        .script_run("bun run build", &["Type error"], Exit::Code(1));
    assert_eq!(deploy_ledger(&h, &cookie).await.1, "Failed");
    assert_eq!(file_record(&h, &cookie).await, stated);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deploy_applies_its_file_when_follow_is_turned_off_while_it_runs() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    following_bun_app(&h, &cookie).await;
    h.platform
        .serve_clone(&[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.4.2\"\n")]);
    let gate = h.platform.gate("git_clone");

    let res = h
        .post_with_cookie("/api/apps/ledger/deploys", "", &cookie)
        .await;
    let id = res.json["id"].as_str().unwrap().to_string();
    wait_for_state(&h, &id, &cookie, "Cloning").await;
    let off = h
        .patch_with_cookie("/api/apps/ledger", r#"{"follow_repo_file":false}"#, &cookie)
        .await;
    assert_eq!(off.status, StatusCode::OK, "{}", off.json);
    gate.open();

    assert_eq!(h.wait_for_deploy(&id, &cookie).await["outcome"], "Live");
    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await.json;
    assert_eq!(app["runtime_version"], "1.4.2");
    assert_eq!(
        app["file_record"],
        json!({ "runtime": "bun", "version": "1.4.2" })
    );
    assert_eq!(app["follow_repo_file"], false);
}

#[tokio::test]
async fn a_following_deploy_moves_a_locked_runtime_version() {
    let (h, cookie, github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.5").await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.6").await;
    github.serve_repo(
        "irixsoft/ledger",
        &[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.4.5\"\n")],
    );
    let mut body: Value = serde_json::from_str(&static_app_json("ledger")).unwrap();
    body["follow_repo_file"] = true.into();
    body["runtime"] = "bun".into();
    body["toolchain"] = "bun".into();
    body["runtime_version"] = "1.4.5".into();
    let created = h.create_app_from(&body.to_string(), &cookie).await;
    assert_eq!(
        created["file_record"],
        json!({ "runtime": "bun", "version": "1.4.5" })
    );

    let refused = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"runtime_version":"1.4.6"}"#,
            &cookie,
        )
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.json);

    h.platform
        .serve_clone(&[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.4.6\"\n")]);
    let (_id, outcome) = deploy_ledger(&h, &cookie).await;
    assert_eq!(outcome, "Live");

    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await.json;
    assert_eq!(app["runtime_version"], "1.4.6");
    assert_eq!(
        app["file_record"],
        json!({ "runtime": "bun", "version": "1.4.6" })
    );

    let locked = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"runtime_version":"1.4.5"}"#,
            &cookie,
        )
        .await;
    assert_eq!(locked.status, StatusCode::CONFLICT, "{}", locked.json);
    assert_eq!(
        locked.json["error"],
        "ferrum.toml sets the version for this app. Change it in the repo, or turn off Follow the repo's file."
    );

    let unlocked = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"runtime_version":"1.4.5","follow_repo_file":false}"#,
            &cookie,
        )
        .await;
    assert_eq!(unlocked.status, StatusCode::OK, "{}", unlocked.json);
    assert_eq!(unlocked.json["runtime_version"], "1.4.5");
    assert_eq!(unlocked.json["follow_repo_file"], false);
}

async fn bun_web_app(h: &Harness, cookie: &str, version: &str, follow: bool) -> StubHealth {
    let mut body: Value = serde_json::from_str(&new_app_json("ledger")).unwrap();
    body["follow_repo_file"] = follow.into();
    body["runtime"] = "bun".into();
    body["toolchain"] = "bun".into();
    body["runtime_version"] = version.into();
    h.create_app_from(&body.to_string(), cookie).await;
    let health = StubHealth::start(200).await;
    h.force_port("ledger", health.port).await;
    health
}

async fn deploy_ref(h: &Harness, cookie: &str, git_ref: &str) -> Value {
    let res = h
        .post_with_cookie(
            "/api/apps/ledger/deploys",
            &format!(r#"{{"ref":"{git_ref}"}}"#),
            cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    let id = res.json["id"].as_str().unwrap().to_string();
    let done = h.wait_for_deploy(&id, cookie).await;
    assert_eq!(done["outcome"], "Live", "{done}");
    done
}

async fn rollback_to(h: &Harness, cookie: &str, release_id: &str) -> Value {
    let res = h
        .post_with_cookie(
            "/api/apps/ledger/rollback",
            &format!(r#"{{"release_id":"{release_id}"}}"#),
            cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    let id = res.json["id"].as_str().unwrap().to_string();
    h.wait_for_deploy(&id, cookie).await
}

#[tokio::test]
async fn a_deploy_records_its_runtime_on_the_release() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.4").await;
    let _health = bun_web_app(&h, &cookie, "1.4.4", false).await;

    deploy_ref(&h, &cookie, "0.3.2").await;

    let releases = h
        .get_with_cookie("/api/apps/ledger/releases", &cookie)
        .await;
    assert_eq!(releases.json[0]["runtime_kind"], "bun");
    assert_eq!(releases.json[0]["runtime_version"], "1.4.4");

    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert_eq!(app.json["current_release"]["runtime_kind"], "bun");
    assert_eq!(app.json["current_release"]["runtime_version"], "1.4.4");

    let read_only = h.machine_token(true).await;
    let listed = h
        .get_with_bearer("/api/apps/ledger/releases", &read_only)
        .await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.json[0]["runtime_kind"], "bun");
    assert_eq!(listed.json[0]["runtime_version"], "1.4.4");
}

#[tokio::test]
async fn rolling_back_to_a_release_whose_runtime_is_not_installed_is_refused_before_touching_units()
{
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.4").await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.5").await;
    let _health = bun_web_app(&h, &cookie, "1.4.4", false).await;

    let first = deploy_ref(&h, &cookie, "0.3.2").await;
    let first_release = first["release_id"].as_str().unwrap().to_string();
    let patch = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"runtime_version":"1.4.5"}"#,
            &cookie,
        )
        .await;
    assert_eq!(patch.status, StatusCode::OK, "{}", patch.json);
    let second = deploy_ref(&h, &cookie, "0.3.3").await;
    let second_release = second["release_id"].as_str().unwrap().to_string();

    sqlx::query("DELETE FROM toolchains WHERE kind = 'bun' AND version = '1.4.4'")
        .execute(&h.db.pool)
        .await
        .unwrap();

    let before = h.platform.calls().len();
    let done = rollback_to(&h, &cookie, &first_release).await;
    assert_eq!(done["outcome"], "Failed", "{done}");
    assert_eq!(
        done["failure_reason"],
        "Release 0.3.2 runs on Bun 1.4.4, which is not installed. Install it from System → Runtimes, then roll back again."
    );
    let calls: Vec<String> = h.platform.calls().into_iter().skip(before).collect();
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("write_file /etc/systemd/system/")
                || c.starts_with("service ")
                || c.starts_with("symlink_swap")),
        "{calls:#?}"
    );
    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await.json;
    assert_eq!(app["runtime_version"], "1.4.5");
    assert_eq!(app["current_release"]["id"], second_release);
}

#[tokio::test]
async fn rolling_back_a_following_app_to_an_uninstalled_manifest_runtime_is_refused() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.4").await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.5").await;
    let _health = bun_web_app(&h, &cookie, "1.4.4", true).await;

    h.platform
        .serve_clone(&[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.4.4\"\n")]);
    let first = deploy_ref(&h, &cookie, "0.3.2").await;
    let first_release = first["release_id"].as_str().unwrap().to_string();

    h.platform
        .serve_clone(&[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.4.5\"\n")]);
    deploy_ref(&h, &cookie, "0.3.3").await;

    sqlx::query("DELETE FROM toolchains WHERE kind = 'bun' AND version = '1.4.4'")
        .execute(&h.db.pool)
        .await
        .unwrap();

    let before = h.platform.calls().len();
    let done = rollback_to(&h, &cookie, &first_release).await;
    assert_eq!(done["outcome"], "Failed", "{done}");
    assert_eq!(
        done["failure_reason"],
        "ferrum.toml asks for Bun 1.4.4, which is not installed. Install it from System → Runtimes, then deploy again."
    );
    let calls: Vec<String> = h.platform.calls().into_iter().skip(before).collect();
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("write_file /etc/systemd/system/")
                || c.starts_with("service ")
                || c.starts_with("symlink_swap")),
        "{calls:#?}"
    );
    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await.json;
    assert_eq!(app["runtime_version"], "1.4.5");
}

#[tokio::test]
async fn rolling_back_to_a_release_without_a_recorded_runtime_skips_the_check() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.4").await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.5").await;
    let _health = bun_web_app(&h, &cookie, "1.4.4", false).await;

    let first = deploy_ref(&h, &cookie, "0.3.2").await;
    let first_release = first["release_id"].as_str().unwrap().to_string();
    sqlx::query("UPDATE releases SET runtime_kind = NULL, runtime_version = NULL WHERE id = ?")
        .bind(&first_release)
        .execute(&h.db.pool)
        .await
        .unwrap();

    let listed = h
        .get_with_cookie("/api/apps/ledger/releases", &cookie)
        .await;
    assert!(listed.json[0]["runtime_kind"].is_null());
    assert!(listed.json[0]["runtime_version"].is_null());

    let patch = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"runtime_version":"1.4.5"}"#,
            &cookie,
        )
        .await;
    assert_eq!(patch.status, StatusCode::OK, "{}", patch.json);
    deploy_ref(&h, &cookie, "0.3.3").await;

    sqlx::query("DELETE FROM toolchains WHERE kind = 'bun'")
        .execute(&h.db.pool)
        .await
        .unwrap();

    let done = rollback_to(&h, &cookie, &first_release).await;
    assert_eq!(done["outcome"], "Live", "{done}");
    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await.json;
    assert_eq!(app["current_release"]["id"], first_release);
    assert_eq!(app["runtime_version"], "1.4.5");

    let id = done["id"].as_str().unwrap();
    let log = h
        .stream_with_cookie(&format!("/api/deploys/{id}/log"), &cookie)
        .await;
    assert!(!log.text.contains("Runtime:"), "{}", log.text);
}

#[tokio::test]
async fn rolling_back_a_following_app_with_runtime_only_manifest_uses_the_releases_version() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.4").await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.5").await;
    let _health = bun_web_app(&h, &cookie, "1.4.4", true).await;

    h.platform
        .serve_clone(&[("ferrum.toml", "runtime = \"bun\"\n")]);
    let first = deploy_ref(&h, &cookie, "0.3.2").await;
    let first_release = first["release_id"].as_str().unwrap().to_string();

    let patch = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"runtime_version":"1.4.5"}"#,
            &cookie,
        )
        .await;
    assert_eq!(patch.status, StatusCode::OK, "{}", patch.json);
    deploy_ref(&h, &cookie, "0.3.3").await;

    let done = rollback_to(&h, &cookie, &first_release).await;
    assert_eq!(done["outcome"], "Live", "{done}");

    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await.json;
    assert_eq!(app["runtime"], "bun");
    assert_eq!(app["runtime_version"], "1.4.4");
    assert_eq!(app["file_record"], json!({ "runtime": "bun" }));
    let unit = h
        .platform
        .written("/etc/systemd/system/ferrum-app-ledger-web.service")
        .unwrap();
    assert!(unit.contains("runtimes/bun/1.4.4"), "{unit}");
}

#[tokio::test]
async fn rolling_back_a_non_following_app_switches_to_the_releases_runtime_and_logs_it() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.4").await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.5").await;
    let _health = bun_web_app(&h, &cookie, "1.4.4", false).await;

    let first = deploy_ref(&h, &cookie, "0.3.2").await;
    let first_release = first["release_id"].as_str().unwrap().to_string();
    let patch = h
        .patch_with_cookie(
            "/api/apps/ledger",
            r#"{"runtime_version":"1.4.5"}"#,
            &cookie,
        )
        .await;
    assert_eq!(patch.status, StatusCode::OK, "{}", patch.json);
    deploy_ref(&h, &cookie, "0.3.3").await;

    let done = rollback_to(&h, &cookie, &first_release).await;
    assert_eq!(done["outcome"], "Live", "{done}");

    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await.json;
    assert_eq!(app["runtime"], "bun");
    assert_eq!(app["runtime_version"], "1.4.4");
    let unit = h
        .platform
        .written("/etc/systemd/system/ferrum-app-ledger-web.service")
        .unwrap();
    assert!(unit.contains("runtimes/bun/1.4.4"), "{unit}");

    let id = done["id"].as_str().unwrap();
    let log = h
        .stream_with_cookie(&format!("/api/deploys/{id}/log"), &cookie)
        .await;
    assert!(
        log.text
            .contains("Runtime: Bun 1.4.5 → 1.4.4, from release 0.3.2"),
        "{}",
        log.text
    );
}

#[tokio::test]
async fn rolling_back_a_following_app_whose_manifest_states_the_runtime_logs_the_manifest_source() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.4").await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.5").await;
    let _health = bun_web_app(&h, &cookie, "1.4.4", true).await;

    h.platform
        .serve_clone(&[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.4.4\"\n")]);
    let first = deploy_ref(&h, &cookie, "0.3.2").await;
    let first_release = first["release_id"].as_str().unwrap().to_string();

    h.platform
        .serve_clone(&[("ferrum.toml", "runtime = \"bun\"\nversion = \"1.4.5\"\n")]);
    deploy_ref(&h, &cookie, "0.3.3").await;

    let done = rollback_to(&h, &cookie, &first_release).await;
    assert_eq!(done["outcome"], "Live", "{done}");

    let app = h.get_with_cookie("/api/apps/ledger", &cookie).await.json;
    assert_eq!(app["runtime"], "bun");
    assert_eq!(app["runtime_version"], "1.4.4");
    let unit = h
        .platform
        .written("/etc/systemd/system/ferrum-app-ledger-web.service")
        .unwrap();
    assert!(unit.contains("runtimes/bun/1.4.4"), "{unit}");

    let id = done["id"].as_str().unwrap();
    let log = h
        .stream_with_cookie(&format!("/api/deploys/{id}/log"), &cookie)
        .await;
    assert!(
        log.text
            .contains("Runtime: Bun 1.4.5 → 1.4.4, from ferrum.toml at 0.3.2"),
        "{}",
        log.text
    );
}

const LEDGER_VHOST: &str = "/etc/nginx/conf.d/ferrum-ledger.conf";

async fn upload_limit(h: &Harness, cookie: &str) -> Value {
    h.get_with_cookie("/api/apps/ledger", cookie).await.json["upload_limit"].clone()
}

fn vhost_limit(h: &Harness) -> String {
    let vhost = h.platform.written(LEDGER_VHOST).unwrap();
    vhost
        .lines()
        .find_map(|l| l.trim().strip_prefix("client_max_body_size "))
        .unwrap_or_else(|| panic!("{vhost}"))
        .to_string()
}

#[tokio::test]
async fn a_following_deploy_takes_the_upload_limit_and_a_file_without_it_brings_back_64m() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    following_bun_app(&h, &cookie).await;
    assert_eq!(upload_limit(&h, &cookie).await, "64m");

    h.platform
        .serve_clone(&[("ferrum.toml", "upload_limit = \"600M\"\n")]);
    let done = deploy_ref(&h, &cookie, "0.3.2").await;
    assert_eq!(upload_limit(&h, &cookie).await, "600m");
    assert_eq!(
        file_record(&h, &cookie).await,
        json!({ "upload_limit": "600m" })
    );
    assert_eq!(vhost_limit(&h), "600m;");
    let id = done["id"].as_str().unwrap();
    let log = h
        .stream_with_cookie(&format!("/api/deploys/{id}/log"), &cookie)
        .await;
    assert!(
        log.text.contains(
            "ferrum.toml read; it names no processes, so the list stays as it is; uploads up to 600 MB"
        ),
        "{}",
        log.text
    );

    h.platform
        .serve_clone(&[("ferrum.toml", "upload_limit = \"1.5G\"\n")]);
    let builds = h.platform.calls_matching("run_scoped").len();
    let (id, outcome) = deploy_ledger(&h, &cookie).await;
    assert_eq!(outcome, "Failed");
    let refused = h
        .get_with_cookie(&format!("/api/deploys/{id}"), &cookie)
        .await
        .json;
    assert_eq!(
        refused["failure_reason"],
        "ferrum.toml could not be read: upload_limit must be a size such as 600M or 2G, between 1M and 10G."
    );
    assert_eq!(
        h.platform.calls_matching("run_scoped").len(),
        builds,
        "refused before anything is built"
    );
    assert_eq!(upload_limit(&h, &cookie).await, "600m");

    h.platform
        .serve_clone(&[("ferrum.toml", "build = \"bun run build\"\n")]);
    deploy_ref(&h, &cookie, "0.3.3").await;
    assert_eq!(upload_limit(&h, &cookie).await, "64m");
    assert_eq!(vhost_limit(&h), "64m;");
}

#[tokio::test]
async fn the_upload_limit_changes_only_while_following_and_a_rollback_brings_back_its_tag_s() {
    let (h, cookie, _github) = signed_in_and_connected().await;
    following_bun_app(&h, &cookie).await;

    h.platform
        .serve_clone(&[("ferrum.toml", "upload_limit = \"2G\"\n")]);
    let first = deploy_ref(&h, &cookie, "0.3.2").await;
    let first_release = first["release_id"].as_str().unwrap().to_string();
    h.platform
        .serve_clone(&[("ferrum.toml", "upload_limit = \"600M\"\n")]);
    deploy_ref(&h, &cookie, "0.3.3").await;
    assert_eq!(upload_limit(&h, &cookie).await, "600m");

    let off = h
        .patch_with_cookie("/api/apps/ledger", r#"{"follow_repo_file":false}"#, &cookie)
        .await;
    assert_eq!(off.status, StatusCode::OK, "{}", off.json);
    assert_eq!(off.json["upload_limit"], "600m");
    h.platform
        .serve_clone(&[("ferrum.toml", "upload_limit = \"1G\"\n")]);
    deploy_ref(&h, &cookie, "0.3.4").await;
    assert_eq!(upload_limit(&h, &cookie).await, "600m");
    assert_eq!(vhost_limit(&h), "600m;");

    let on = h
        .patch_with_cookie("/api/apps/ledger", r#"{"follow_repo_file":true}"#, &cookie)
        .await;
    assert_eq!(on.status, StatusCode::OK, "{}", on.json);
    let done = rollback_to(&h, &cookie, &first_release).await;
    assert_eq!(done["outcome"], "Live", "{done}");
    assert_eq!(upload_limit(&h, &cookie).await, "2g");
    assert_eq!(vhost_limit(&h), "2g;");
}

#[tokio::test]
async fn deploying_an_unsafe_git_ref_is_refused_before_calling_github() {
    let (h, cookie, github) = signed_in_and_connected().await;
    h.create_app("ledger", &cookie).await;
    let before = github.mint_calls();

    for bad in [
        "../../../irixsoft/notes/commits/main",
        "--upload-pack=id",
        "main?x=1",
        "main#frag",
        "main%2e",
    ] {
        let body = json!({ "ref": bad }).to_string();
        let res = h
            .post_with_cookie("/api/apps/ledger/deploys", &body, &cookie)
            .await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{bad}: {}", res.text);
    }
    assert_eq!(github.mint_calls(), before);
}
