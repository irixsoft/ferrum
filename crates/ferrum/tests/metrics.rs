mod support;

use axum::http::StatusCode;
use ferrum_core::metrics::Sampler;
use ferrum_core::postgres::connections::QUERY;
use ferrum_platform::{CgroupStats, ProcStat};
use serde_json::json;
use support::signed_in;

#[tokio::test]
async fn each_role_reads_its_own_connections_now_against_its_own_limit() {
    let (h, cookie) = signed_in().await;
    h.platform.set_postgres_major(18);
    let made = h
        .post_with_cookie("/api/databases", r#"{"name":"ledger_prod"}"#, &cookie)
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.json);
    let role = h
        .post_with_cookie(
            "/api/databases/ledger_prod/roles",
            r#"{"name":"app","connection_limit":5}"#,
            &cookie,
        )
        .await;
    assert_eq!(role.status, StatusCode::CREATED, "{}", role.json);
    h.platform.answer_sql(
        "pg_stat_activity",
        "ledger_prod|ledger_prod|active|1\n\
         ledger_prod|ledger_prod|idle|19\n\
         ledger_prod|ledger_prod_app|idle|3\n\
         ||active|1\n",
    );
    Sampler::new(h.db.clone(), h.platform.clone())
        .tick()
        .await
        .unwrap();
    let counted = format!("postgres_sql postgres {QUERY}");
    let before = h.platform.calls_matching(&counted).len();

    let res = h
        .get_with_cookie("/api/databases/ledger_prod/connections?range=1h", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.json);
    let roles = &res.json["roles"];
    assert_eq!(roles.as_array().unwrap().len(), 2, "{roles}");
    assert_eq!(roles[0]["role"], "ledger_prod");
    assert_eq!(roles[0]["owner"], true);
    assert_eq!(roles[0]["limit"], 20);
    assert_eq!(roles[0]["now"], json!({ "busy": 1, "idle": 19 }));
    assert_eq!(roles[0]["points"][0]["busy"], 1);
    assert_eq!(roles[0]["points"][0]["idle"], 19);
    assert_eq!(roles[1]["role"], "ledger_prod_app");
    assert_eq!(roles[1]["owner"], false);
    assert_eq!(roles[1]["limit"], 5);
    assert_eq!(roles[1]["now"], json!({ "busy": 0, "idle": 3 }));
    assert_eq!(h.platform.calls_matching(&counted).len(), before + 1);

    let missing = h
        .get_with_cookie("/api/databases/nope/connections", &cookie)
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_chart_still_answers_when_postgres_cannot_count_connections_now() {
    let (h, cookie) = signed_in().await;
    h.platform.set_postgres_major(18);
    let made = h
        .post_with_cookie("/api/databases", r#"{"name":"ledger_prod"}"#, &cookie)
        .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.json);
    h.platform.answer_sql(
        "pg_stat_activity",
        "ledger_prod|ledger_prod|active|1\nledger_prod|ledger_prod|idle|19\n",
    );
    Sampler::new(h.db.clone(), h.platform.clone())
        .tick()
        .await
        .unwrap();

    h.platform.fail_next("pg_stat_activity");
    let res = h
        .get_with_cookie("/api/databases/ledger_prod/connections?range=1h", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.json);
    let owner = &res.json["roles"][0];
    assert_eq!(owner["now"], serde_json::Value::Null);
    assert_eq!(owner["points"][0]["idle"], 19);
}

#[tokio::test]
async fn two_ticks_of_the_sampler_put_the_host_and_the_app_on_their_charts() {
    let (h, cookie) = signed_in().await;
    h.create_app("ledger", &cookie).await;
    h.platform.set_cgroup(
        "ferrum-app-ledger-web",
        CgroupStats {
            memory_current: 100 * 1024 * 1024,
            memory_peak: 150 * 1024 * 1024,
            cpu_usage_usec: 0,
        },
    );
    let empty = h.get_with_cookie("/api/metrics?range=1h", &cookie).await;
    assert_eq!(empty.status, StatusCode::OK, "{}", empty.json);
    assert!(empty.json["t"].as_array().unwrap().is_empty());
    assert!(empty.json["values"]["cpu"].as_array().unwrap().is_empty());

    let mut sampler = Sampler::new(h.db.clone(), h.platform.clone());
    sampler.tick().await.unwrap();
    h.platform.set_proc_stat(ProcStat {
        busy_ticks: 1300,
        total_ticks: 5000,
    });
    h.platform.set_cgroup(
        "ferrum-app-ledger-web",
        CgroupStats {
            memory_current: 100 * 1024 * 1024,
            memory_peak: 150 * 1024 * 1024,
            cpu_usage_usec: 250_000,
        },
    );
    sampler.tick().await.unwrap();

    let host = h.get_with_cookie("/api/metrics?range=1h", &cookie).await;
    assert_eq!(host.json["t"].as_array().unwrap().len(), 1);
    assert_eq!(host.json["values"]["cpu"][0], 30.0);
    assert_eq!(host.json["values"]["memory"][0], 50.0);

    let app = h
        .get_with_cookie("/api/apps/ledger/metrics?range=24h", &cookie)
        .await;
    assert_eq!(app.status, StatusCode::OK, "{}", app.json);
    assert_eq!(app.json["t"].as_array().unwrap().len(), 1);
    assert_eq!(app.json["values"]["memory"][0], 100.0);
    assert!(app.json["values"]["cpu"][0].as_f64().unwrap() > 0.0);

    let shown = h.get_with_cookie("/api/apps/ledger", &cookie).await;
    assert!(shown.json["cpu_pct"].as_f64().unwrap() > 0.0);
    let card = h.get_with_cookie("/api/host", &cookie).await;
    assert_eq!(card.json["cpu_pct"], 30.0);

    let bad = h.get_with_cookie("/api/metrics?range=1y", &cookie).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let missing = h.get_with_cookie("/api/apps/nope/metrics", &cookie).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let token = h.machine_token(true).await;
    assert_eq!(
        h.get_with_bearer("/api/metrics?range=7d", &token)
            .await
            .status,
        StatusCode::OK
    );
}
