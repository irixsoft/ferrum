mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrum_core::deploy::{self, Commit, Trigger};
use ferrum_core::runtime::RuntimeKind;
use serde_json::Value;
use support::{HOSTNAME, Harness, Res, signed_in, signed_in_and_connected, static_app_json};

const PANEL_ONLY: &str = "Sign in to the panel to do that.";
const READ_ONLY: &str = "That API token is read-only.";
const BANNED: &str = "198.51.100.9";
const NEW_RULE: &str = r#"{"port":"5353","protocol":"udp","from":"","note":"mdns"}"#;
const TURN_RULE: &str = r#"{"port":"3478","protocol":"udp","destination":null,"from":"Anywhere","action":"allow","direction":"in","ip":"both","note":"coturn","protected":false}"#;
const FIVE_IN_AN_HOUR: &str =
    r#"{"failures":5,"window":"1h","first_ban":"1d","repeat_offenders":false}"#;

async fn with_token(h: &Harness, method: &str, uri: &str, body: &str, token: &str) -> Res {
    h.send(
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

async fn row_counts(h: &Harness) -> Vec<(String, i64)> {
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(&h.db.pool)
            .await
            .unwrap();
    let mut counts = Vec::new();
    for table in tables {
        let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM \"{table}\""))
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
        counts.push((table, count));
    }
    counts
}

async fn views(h: &Harness, cookie: &str, deploy_id: &str) -> Vec<Value> {
    let mut seen = Vec::new();
    for uri in [
        "/api/apps/ledger".to_string(),
        "/api/databases".to_string(),
        "/api/redis".to_string(),
        "/api/dns-providers".to_string(),
        "/api/github/status".to_string(),
        format!("/api/deploys/{deploy_id}"),
        "/api/security".to_string(),
        "/api/runtimes".to_string(),
        "/api/tokens".to_string(),
        "/api/users".to_string(),
    ] {
        let mut res = h.get_with_cookie(&uri, cookie).await;
        assert_eq!(res.status, StatusCode::OK, "{uri}: {}", res.json);
        if uri == "/api/tokens"
            && let Some(items) = res.json.as_array_mut()
        {
            for item in items {
                if item["name"] == "agent" {
                    item["last_used"] = Value::Null;
                }
            }
        }
        seen.push(res.json);
    }
    seen
}

#[tokio::test]
async fn a_write_token_is_refused_every_host_security_write_and_deletion_and_nothing_changes() {
    let (h, cookie) = signed_in().await;
    h.create_app("ledger", &cookie).await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.6").await;
    h.platform.set_postgres_major(18);
    let made = h
        .post_with_cookie(
            "/api/databases",
            r#"{"name":"ledger_prod","app_slug":"ledger"}"#,
            &cookie,
        )
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.json);
    let role = h
        .post_with_cookie(
            "/api/databases/ledger_prod/roles",
            r#"{"name":"app","connection_limit":10}"#,
            &cookie,
        )
        .await;
    assert_eq!(role.status, StatusCode::CREATED, "{}", role.json);
    h.platform.set_active("ferrum-redis-ledger");
    let redis = h
        .post_with_cookie("/api/apps/ledger/redis", "", &cookie)
        .await;
    assert_eq!(redis.status, StatusCode::CREATED, "{}", redis.json);
    let github = h.connect_github().await;
    sqlx::query(
        "INSERT INTO dns_providers (id, name, kind, credentials) VALUES ('dns1', 'Cloudflare main', 'cloudflare', 'sealed')",
    )
    .execute(&h.db.pool)
    .await
    .unwrap();
    let app = ferrum_core::apps::by_slug(&h.db, "ledger")
        .await
        .unwrap()
        .unwrap();
    let queued = deploy::create(&h.db, &app, Trigger::Cli, "main", &Commit::default())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO snapshots (id, database_id, path) SELECT 'snap1', id, '/var/lib/ferrum/snapshots/ledger_prod/one.dump' FROM databases WHERE name = 'ledger_prod'",
    )
    .execute(&h.db.pool)
    .await
    .unwrap();
    h.platform
        .set_ufw(Some(vec![serde_json::from_str(TURN_RULE).unwrap()]));
    h.platform.set_active("fail2ban");
    h.platform.set_jails(&["sshd"]);
    h.platform.ban("sshd", BANNED);
    h.platform.add_key("saeed@laptop");
    let allow = h
        .post_with_cookie(
            "/api/security/allowlist",
            r#"{"ip":"203.0.113.0/24"}"#,
            &cookie,
        )
        .await;
    assert_eq!(allow.status, StatusCode::OK, "{}", allow.json);
    let minted = h
        .post_with_cookie("/api/tokens", r#"{"name":"other"}"#, &cookie)
        .await;
    assert_eq!(minted.status, StatusCode::OK, "{}", minted.json);
    let other_token = minted.json["token"]["id"].as_str().unwrap().to_string();
    let teammate = h
        .post_with_cookie("/api/users", r#"{"name":"Teammate"}"#, &cookie)
        .await;
    assert_eq!(teammate.status, StatusCode::OK, "{}", teammate.json);
    let teammate_id = teammate.json["user"]["id"].as_str().unwrap().to_string();

    let token = h.machine_token(false).await;
    let unban = format!("/api/security/bans/{BANNED}/unban");
    let confirm = format!(r#"{{"name":"{HOSTNAME}"}}"#);
    let disconnect = format!("/api/github/{}", github.app_id);
    let cancel = format!("/api/deploys/{}/cancel", queued.id);
    let revoke_token = format!("/api/tokens/{other_token}");
    let reenroll = format!("/api/users/{teammate_id}/enrollment");
    let remove_user = format!("/api/users/{teammate_id}");
    let refused = [
        ("POST", "/api/security/firewall", ""),
        ("POST", "/api/security/firewall/rules", NEW_RULE),
        ("DELETE", "/api/security/firewall/rules", TURN_RULE),
        ("POST", "/api/security/fail2ban", ""),
        ("PUT", "/api/security/fail2ban/settings", FIVE_IN_AN_HOUR),
        ("POST", unban.as_str(), ""),
        (
            "POST",
            "/api/security/allowlist",
            r#"{"ip":"198.51.100.7"}"#,
        ),
        ("DELETE", "/api/security/allowlist/203.0.113.0%2F24", ""),
        (
            "POST",
            "/api/security/ssh/disable-passwords",
            confirm.as_str(),
        ),
        ("POST", "/api/security/updates", ""),
        ("DELETE", "/api/apps/ledger", r#"{"name":"ledger"}"#),
        ("DELETE", "/api/apps/ledger/domains/ledger.example.com", ""),
        ("PATCH", "/api/apps/ledger", r#"{"domains":[]}"#),
        ("DELETE", "/api/apps/ledger/redis", ""),
        ("DELETE", "/api/apps/ledger/databases/ledger_prod", ""),
        (
            "DELETE",
            "/api/databases/ledger_prod",
            r#"{"name":"ledger_prod"}"#,
        ),
        ("DELETE", "/api/databases/ledger_prod/roles/app", ""),
        ("DELETE", "/api/dns-providers/dns1", ""),
        ("POST", "/api/github/connect", ""),
        ("DELETE", disconnect.as_str(), ""),
        ("POST", cancel.as_str(), ""),
        ("POST", "/api/snapshots/snap1/restore", ""),
        ("DELETE", "/api/runtimes/bun/1.4.6", ""),
        ("POST", "/api/tokens", r#"{"name":"extra"}"#),
        ("DELETE", revoke_token.as_str(), ""),
        ("POST", "/api/users", r#"{"name":"Intruder"}"#),
        ("POST", reenroll.as_str(), ""),
        ("DELETE", remove_user.as_str(), ""),
    ];

    let views_before = views(&h, &cookie, &queued.id).await;
    let calls_before = h.platform.calls();
    let rows_before = row_counts(&h).await;
    for (method, uri, body) in refused {
        let res = with_token(&h, method, uri, body, &token).await;
        assert_eq!(
            res.status,
            StatusCode::FORBIDDEN,
            "{method} {uri}: {}",
            res.json
        );
        assert_eq!(res.json["error"], PANEL_ONLY, "{method} {uri}");
    }
    assert_eq!(h.platform.calls(), calls_before, "the host was not touched");
    assert_eq!(row_counts(&h).await, rows_before);
    assert_eq!(views(&h, &cookie, &queued.id).await, views_before);
}

#[tokio::test]
async fn a_write_token_is_refused_before_its_request_body_is_read() {
    let (h, cookie) = signed_in().await;
    h.create_app("ledger", &cookie).await;
    let token = h.machine_token(false).await;
    for (method, uri) in [
        ("DELETE", "/api/apps/ledger"),
        ("DELETE", "/api/databases/ledger_prod"),
        ("POST", "/api/security/allowlist"),
        ("POST", "/api/security/ssh/disable-passwords"),
        ("POST", "/api/security/firewall/rules"),
        ("DELETE", "/api/security/firewall/rules"),
        ("PUT", "/api/security/fail2ban/settings"),
        ("POST", "/api/tokens"),
        ("POST", "/api/users"),
    ] {
        let res = h
            .send(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_eq!(res.json["error"], PANEL_ONLY, "{method} {uri}");
    }
    assert_eq!(
        h.get_with_cookie("/api/apps/ledger", &cookie).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_read_only_token_is_refused_every_write_added_in_the_release() {
    let (h, cookie) = signed_in().await;
    h.pretend_toolchain(RuntimeKind::Bun, "1.4.6").await;
    h.platform
        .set_ufw(Some(vec![serde_json::from_str(TURN_RULE).unwrap()]));
    h.platform.set_active("fail2ban");
    let allow = h
        .post_with_cookie(
            "/api/security/allowlist",
            r#"{"ip":"203.0.113.0/24"}"#,
            &cookie,
        )
        .await;
    assert_eq!(allow.status, StatusCode::OK, "{}", allow.json);
    let minted = h
        .post_with_cookie("/api/tokens", r#"{"name":"other"}"#, &cookie)
        .await;
    assert_eq!(minted.status, StatusCode::OK, "{}", minted.json);
    let other_token = minted.json["token"]["id"].as_str().unwrap().to_string();
    let revoke_token = format!("/api/tokens/{other_token}");

    let token = h.machine_token(true).await;
    let calls_before = h.platform.calls();
    let rows_before = row_counts(&h).await;
    for (method, uri, body) in [
        ("POST", "/api/security/firewall/rules", NEW_RULE),
        ("DELETE", "/api/security/firewall/rules", TURN_RULE),
        ("PUT", "/api/security/fail2ban/settings", FIVE_IN_AN_HOUR),
        ("DELETE", "/api/security/allowlist/203.0.113.0%2F24", ""),
        ("POST", "/api/runtimes/bun/1.4.5", ""),
        ("DELETE", "/api/runtimes/bun/1.4.6", ""),
        ("POST", "/api/host/upgrade-notice/hide", ""),
        ("DELETE", revoke_token.as_str(), ""),
    ] {
        let res = with_token(&h, method, uri, body, &token).await;
        assert_eq!(
            res.status,
            StatusCode::FORBIDDEN,
            "{method} {uri}: {}",
            res.json
        );
        assert_eq!(res.json["error"], READ_ONLY, "{method} {uri}");
    }
    assert_eq!(h.platform.calls(), calls_before);
    assert_eq!(row_counts(&h).await, rows_before);
    assert_eq!(
        h.get_with_cookie("/api/host", &cookie).await.json["release"]["upgrade_notice"],
        true
    );
}

#[tokio::test]
async fn a_signed_in_person_deletes_an_app() {
    let (h, cookie) = signed_in().await;
    h.create_app("ledger", &cookie).await;
    let deleted = h
        .delete_json_with_cookie("/api/apps/ledger", r#"{"name":"ledger"}"#, &cookie)
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.json);
    assert_eq!(
        h.get_with_cookie("/api/apps/ledger", &cookie).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_write_token_rolls_an_app_back_and_restores_its_snapshot() {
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
    let releases = h.get_with_cookie("/api/apps/docs/releases", &cookie).await;
    let first_release = releases.json[1]["id"].as_str().unwrap().to_string();

    let token = h.machine_token(false).await;
    let res = h
        .post_with_bearer(
            "/api/apps/docs/rollback",
            &format!(r#"{{"release_id":"{first_release}","restore_deploy_id":"{second_id}"}}"#),
            &token,
        )
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    assert_eq!(res.json["trigger"], "rollback");
    let done = h
        .wait_for_deploy(res.json["id"].as_str().unwrap(), &cookie)
        .await;
    assert_eq!(done["outcome"], "Live", "{done}");
    assert_eq!(
        h.platform
            .calls_matching("postgres_restore_as docs_prod docs_prod")
            .len(),
        1
    );
}
