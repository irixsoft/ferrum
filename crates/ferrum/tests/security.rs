mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrum_platform::ubuntu::{APT_AUTO_UPGRADES, FAIL2BAN_JAIL_LOCAL, SSHD_DROPIN};
use ferrum_platform::{Platform, Sshd};
use support::{HOSTNAME, signed_in};

#[tokio::test]
async fn the_firewall_reads_the_ssh_port_first_and_refuses_a_second_enable() {
    let (h, cookie) = signed_in().await;
    h.platform.set_sshd(Sshd {
        port: 2222,
        password_auth: true,
    });
    let before = h.get_with_cookie("/api/security", &cookie).await;
    assert_eq!(before.status, StatusCode::OK, "{}", before.json);
    assert_eq!(before.json["firewall"]["enabled"], false);
    assert_eq!(before.json["firewall"]["ssh_port"], 2222);
    assert_eq!(before.json["bans"]["on"], false);
    assert_eq!(before.json["updates"]["enabled"], false);
    assert_eq!(before.json["ssh"]["port"], 2222);
    assert_eq!(before.json["ssh"]["password_auth"], true);
    assert_eq!(before.json["ssh"]["keys"], serde_json::json!([]));

    assert_eq!(before.json["jobs"]["firewall"]["running"], false);

    let gate = h.platform.gate("install_packages ufw");
    let res = h
        .post_with_cookie("/api/security/firewall", "", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    assert_eq!(
        res.json["jobs"]["firewall"]["running"], true,
        "{}",
        res.json
    );
    assert_eq!(res.json["firewall"]["enabled"], false);
    let twice = h
        .post_with_cookie("/api/security/firewall", "", &cookie)
        .await;
    assert_eq!(twice.status, StatusCode::CONFLICT, "{}", twice.json);
    assert_eq!(
        twice.json["error"],
        "The firewall is already being enabled."
    );
    gate.open();
    let after = settled(&h, &cookie, "firewall").await;
    assert_eq!(after["jobs"]["firewall"]["error"], serde_json::Value::Null);

    let calls = h.platform.calls();
    let apply = calls
        .iter()
        .position(|c| c == "ufw_apply 2222/tcp 80/tcp 443/tcp")
        .unwrap();
    let up = calls.iter().position(|c| c == "ufw_enable").unwrap();
    let install = calls
        .iter()
        .position(|c| c == "install_packages ufw")
        .unwrap();
    let read = calls[..install]
        .iter()
        .rposition(|c| c == "sshd_effective")
        .unwrap();
    assert!(
        read < install && install < apply && apply < up,
        "{calls:#?}"
    );
    assert_eq!(after["firewall"]["persisted"], false);
    assert_eq!(after["firewall"]["enabled"], true);
    assert_eq!(after["firewall"]["rules"].as_array().unwrap().len(), 3);
    assert_eq!(after["firewall"]["rules"][0]["port"], "2222");
    assert_eq!(after["firewall"]["rules"][0]["protocol"], "tcp");

    let again = h
        .post_with_cookie("/api/security/firewall", "", &cookie)
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.json);
    assert_eq!(again.json["error"], "The firewall is already enabled.");
    assert_eq!(h.platform.calls_matching("ufw_apply").len(), 1);

    let token = h.machine_token(true).await;
    assert_eq!(
        h.get_with_bearer("/api/security", &token).await.status,
        StatusCode::OK
    );
    for uri in [
        "/api/security/firewall",
        "/api/security/fail2ban",
        "/api/security/updates",
        "/api/security/ssh/disable-passwords",
    ] {
        let refused = h.post_with_bearer(uri, "{}", &token).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{uri}");
    }
    assert!(h.platform.written(FAIL2BAN_JAIL_LOCAL).is_none());
    assert!(h.platform.written(SSHD_DROPIN).is_none());
    assert_eq!(
        h.get("/api/security").await.status,
        StatusCode::UNAUTHORIZED
    );
}

/// The enables finish on a blocking thread; this waits for the named job to leave `running`.
async fn settled(h: &support::Harness, cookie: &str, job: &str) -> serde_json::Value {
    for _ in 0..500 {
        let res = h.get_with_cookie("/api/security", cookie).await;
        if res.json["jobs"][job]["running"] == false {
            return res.json;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{job} never settled");
}

#[tokio::test]
async fn fail2ban_is_enabled_bans_are_listed_unbanned_and_addresses_allowlisted() {
    let (h, cookie) = signed_in().await;
    h.platform.fail_next("install_packages fail2ban");
    let failed = h
        .post_with_cookie("/api/security/fail2ban", "", &cookie)
        .await;
    assert_eq!(failed.status, StatusCode::ACCEPTED, "{}", failed.json);
    let outcome = settled(&h, &cookie, "fail2ban").await;
    assert!(
        outcome["jobs"]["fail2ban"]["error"]
            .as_str()
            .unwrap()
            .starts_with("The host refused: "),
        "{outcome}"
    );
    assert!(h.platform.written(FAIL2BAN_JAIL_LOCAL).is_none());

    let res = h
        .post_with_cookie("/api/security/fail2ban", "", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    let done = settled(&h, &cookie, "fail2ban").await;
    assert_eq!(done["jobs"]["fail2ban"]["error"], serde_json::Value::Null);
    let jail = h.platform.written(FAIL2BAN_JAIL_LOCAL).unwrap();
    assert!(
        jail.contains("[sshd]\nenabled = true\nport = 22\n"),
        "{jail}"
    );
    assert!(jail.contains("[nginx-limit-req]"));
    assert!(
        h.platform
            .calls()
            .contains(&"service enable-now fail2ban".to_string())
    );

    h.platform.set_active("fail2ban");
    h.platform.set_jails(&["sshd", "nginx-botsearch"]);
    h.platform.ban("sshd", "45.148.10.87");
    h.platform.ban("nginx-botsearch", "45.148.10.87");
    let listed = h.get_with_cookie("/api/security", &cookie).await;
    assert_eq!(listed.json["bans"]["on"], true);
    assert_eq!(listed.json["bans"]["jails"].as_array().unwrap().len(), 2);
    let banned = listed.json["bans"]["banned"].as_array().unwrap();
    assert_eq!(banned.len(), 2);
    assert_eq!(banned[0]["ip"], "45.148.10.87");
    assert_eq!(banned[0]["jail"], "sshd");
    assert_eq!(banned[0]["banned_at"], "2026-09-02T10:12:33Z");

    let unban = h
        .post_with_cookie("/api/security/bans/45.148.10.87/unban", "", &cookie)
        .await;
    assert_eq!(unban.status, StatusCode::NO_CONTENT, "{}", unban.json);
    assert_eq!(h.platform.calls_matching("fail2ban_unban").len(), 2);
    let missing = h
        .post_with_cookie("/api/security/bans/45.148.10.87/unban", "", &cookie)
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.json);

    let bad = h
        .post_with_cookie("/api/security/allowlist", r#"{"ip":"home"}"#, &cookie)
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{}", bad.json);
    assert_eq!(bad.json["error"], "home is not an IP address or range.");
    let good = h
        .post_with_cookie(
            "/api/security/allowlist",
            r#"{"ip":"203.0.113.9"}"#,
            &cookie,
        )
        .await;
    assert_eq!(good.status, StatusCode::OK, "{}", good.json);
    assert_eq!(
        good.json["bans"]["allowlist"],
        serde_json::json!(["203.0.113.9"])
    );
    let jail = h.platform.written(FAIL2BAN_JAIL_LOCAL).unwrap();
    assert!(
        jail.contains("ignoreip = 127.0.0.1/8 ::1 203.0.113.9\n"),
        "{jail}"
    );
    assert_eq!(
        h.platform.calls_matching("service reload fail2ban").len(),
        1
    );

    let range = h
        .post_with_cookie(
            "/api/security/allowlist",
            r#"{"ip":"203.0.113.7/24"}"#,
            &cookie,
        )
        .await;
    assert_eq!(range.status, StatusCode::OK, "{}", range.json);
    assert_eq!(
        range.json["bans"]["allowlist"],
        serde_json::json!(["203.0.113.9", "203.0.113.0/24"])
    );
    let removed = h
        .delete_with_cookie("/api/security/allowlist/203.0.113.0%2F24", &cookie)
        .await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.json);
    assert_eq!(
        removed.json["bans"]["allowlist"],
        serde_json::json!(["203.0.113.9"])
    );
    assert!(
        h.platform
            .written(FAIL2BAN_JAIL_LOCAL)
            .unwrap()
            .contains("ignoreip = 127.0.0.1/8 ::1 203.0.113.9\n")
    );
}

const SETTINGS: &str = "/api/security/fail2ban/settings";
const FIVE_IN_AN_HOUR: &str =
    r#"{"failures":5,"window":"1h","first_ban":"1d","repeat_offenders":false}"#;

#[tokio::test]
async fn saving_settings_while_fail2ban_is_off_is_refused() {
    let (h, cookie) = signed_in().await;
    let res = h.put_with_cookie(SETTINGS, FIVE_IN_AN_HOUR, &cookie).await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.json);
    assert_eq!(res.json["error"], "fail2ban is off; turn it on first.");
    assert!(h.platform.calls_matching("write_file").is_empty());
    let view = h.get_with_cookie("/api/security", &cookie).await;
    assert_eq!(view.json["bans"]["on"], false);
    assert_eq!(view.json["bans"]["settings"]["failures"], 3);
}

#[tokio::test]
async fn a_settings_save_with_21_failures_is_rejected_and_nothing_is_stored_or_written() {
    let (h, cookie) = signed_in().await;
    h.platform.set_active("fail2ban");
    let res = h
        .put_with_cookie(
            SETTINGS,
            r#"{"failures":21,"window":"1h","first_ban":"1d","repeat_offenders":false}"#,
            &cookie,
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.json);
    assert!(h.platform.calls_matching("write_file").is_empty());
    assert!(h.platform.calls_matching("fail2ban_check").is_empty());
    let view = h.get_with_cookie("/api/security", &cookie).await;
    assert_eq!(view.json["bans"]["settings"]["failures"], 3);

    let saved = h.put_with_cookie(SETTINGS, FIVE_IN_AN_HOUR, &cookie).await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.json);
    assert_eq!(
        saved.json["bans"]["settings"],
        serde_json::from_str::<serde_json::Value>(FIVE_IN_AN_HOUR).unwrap()
    );
    assert!(
        h.platform
            .written(FAIL2BAN_JAIL_LOCAL)
            .unwrap()
            .contains("maxretry = 5\n")
    );
}

#[tokio::test]
async fn a_write_token_is_refused_the_settings_save_and_an_allowlist_removal() {
    let (h, cookie) = signed_in().await;
    h.platform.set_active("fail2ban");
    let added = h
        .post_with_cookie(
            "/api/security/allowlist",
            r#"{"ip":"203.0.113.0/24"}"#,
            &cookie,
        )
        .await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.json);
    let before = h.get_with_cookie("/api/security", &cookie).await.json;
    let calls = h.platform.calls();
    let token = h.machine_token(false).await;

    for body in [FIVE_IN_AN_HOUR, "", r#"{"failures":21}"#] {
        let refused = h
            .send(
                Request::builder()
                    .method("PUT")
                    .uri(SETTINGS)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(refused.json["error"], "Sign in to the panel to do that.");
    }
    let removal = h
        .delete_with_bearer("/api/security/allowlist/203.0.113.0%2F24", &token)
        .await;
    assert_eq!(removal.status, StatusCode::FORBIDDEN, "{}", removal.json);
    assert_eq!(removal.json["error"], "Sign in to the panel to do that.");

    assert_eq!(h.platform.calls(), calls);
    assert_eq!(
        h.get_with_cookie("/api/security", &cookie).await.json,
        before
    );
}

#[tokio::test]
async fn updates_and_password_login_are_switched_behind_their_guards() {
    let (h, cookie) = signed_in().await;
    let res = h
        .post_with_cookie("/api/security/updates", "", &cookie)
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.json);
    let done = settled(&h, &cookie, "updates").await;
    assert!(
        h.platform
            .written(APT_AUTO_UPGRADES)
            .unwrap()
            .contains("Unattended-Upgrade \"1\"")
    );
    assert_eq!(done["updates"]["enabled"], true);

    let wrong = h
        .post_with_cookie(
            "/api/security/ssh/disable-passwords",
            r#"{"name":"nope"}"#,
            &cookie,
        )
        .await;
    assert_eq!(wrong.status, StatusCode::BAD_REQUEST, "{}", wrong.json);
    assert_eq!(
        wrong.json["error"],
        format!("Type the hostname, {HOSTNAME}, to confirm.")
    );
    let body = format!(r#"{{"name":"{HOSTNAME}"}}"#);
    let no_keys = h
        .post_with_cookie("/api/security/ssh/disable-passwords", &body, &cookie)
        .await;
    assert_eq!(no_keys.status, StatusCode::BAD_REQUEST, "{}", no_keys.json);
    assert!(
        no_keys.json["error"]
            .as_str()
            .unwrap()
            .contains("/root/.ssh/authorized_keys"),
        "{}",
        no_keys.json
    );
    assert!(h.platform.written(SSHD_DROPIN).is_none());
    assert!(
        h.platform
            .calls_matching("service reload-or-restart")
            .is_empty()
    );

    h.platform.add_key("saeed@laptop");
    let listed = h.get_with_cookie("/api/security", &cookie).await;
    assert_eq!(listed.json["ssh"]["keys"][0]["comment"], "saeed@laptop");
    assert_eq!(listed.json["ssh"]["keys"][0]["kind"], "ED25519");
    let done = h
        .post_with_cookie("/api/security/ssh/disable-passwords", &body, &cookie)
        .await;
    assert_eq!(done.status, StatusCode::NO_CONTENT, "{}", done.json);
    assert_eq!(
        h.platform.written(SSHD_DROPIN).as_deref(),
        Some("PasswordAuthentication no\nKbdInteractiveAuthentication no\n")
    );
    let calls = h.platform.calls();
    let tested = calls.iter().position(|c| c == "sshd_test").unwrap();
    let reloaded = calls
        .iter()
        .position(|c| c == "service reload-or-restart ssh")
        .unwrap();
    assert!(tested < reloaded);
}

const RULES: &str = "/api/security/firewall/rules";
const COTURN: &str = r#"{"port":"3478","protocol":"udp","from":"","note":"coturn"}"#;

#[tokio::test]
async fn a_write_token_is_refused_a_firewall_rule_and_nothing_is_added() {
    let (h, cookie) = signed_in().await;
    h.platform.set_ufw(Some(Vec::new()));
    let token = h.machine_token(false).await;
    for body in [COTURN, "", r#"{"port":70000}"#] {
        let refused = h.post_with_bearer(RULES, body, &token).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(refused.json["error"], "Sign in to the panel to do that.");
    }
    assert!(h.platform.calls_matching("ufw_add").is_empty());
    assert_eq!(h.platform.ufw_status().unwrap(), Some(Vec::new()));

    let added = h.post_with_cookie(RULES, COTURN, &cookie).await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.json);
    assert_eq!(added.json["enabled"], true);
    let rule = &added.json["rules"][0];
    assert_eq!(
        (&rule["port"], &rule["protocol"], &rule["from"]),
        (&"3478".into(), &"udp".into(), &"Anywhere".into())
    );
    assert_eq!(
        (&rule["ip"], &rule["note"]),
        (&"both".into(), &"coturn".into())
    );
}

#[tokio::test]
async fn an_add_is_refused_while_the_firewall_is_off_and_each_refusal_has_its_message() {
    let (h, cookie) = signed_in().await;
    let off = h.post_with_cookie(RULES, COTURN, &cookie).await;
    assert_eq!(off.status, StatusCode::CONFLICT, "{}", off.json);
    assert_eq!(off.json["error"], "The firewall is off; turn it on first.");
    assert!(h.platform.calls_matching("ufw_add").is_empty());

    h.platform.set_ufw(Some(Vec::new()));
    let bad = h
        .post_with_cookie(
            RULES,
            r#"{"port":"70000","protocol":"udp","from":"","note":""}"#,
            &cookie,
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        bad.json["error"],
        "Port must be a number from 1 to 65535, or a range such as 49160:49200."
    );
    let both = r#"{"port":"3478","protocol":"both","from":"Anywhere","note":""}"#;
    let added = h.post_with_cookie(RULES, both, &cookie).await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.json);
    assert_eq!(added.json["rules"].as_array().unwrap().len(), 2);
    let again = h.post_with_cookie(RULES, both, &cookie).await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(again.json["error"], "That rule is already there.");

    h.platform.fail_next("ufw_add 53/udp");
    let host = h
        .post_with_cookie(
            RULES,
            r#"{"port":"53","protocol":"udp","from":"","note":""}"#,
            &cookie,
        )
        .await;
    assert_eq!(host.status, StatusCode::BAD_REQUEST);
    assert_eq!(host.json["error"], "The host refused: scripted failure");
}

const TURN: &str = r#"{"port":"3478","protocol":"udp","destination":null,"from":"Anywhere","action":"allow","direction":"in","ip":"both","note":"coturn","protected":false}"#;

#[tokio::test]
async fn a_write_token_is_refused_a_rule_removal_and_the_rule_stays() {
    let (h, cookie) = signed_in().await;
    h.platform.set_ufw(Some(Vec::new()));
    let added = h.post_with_cookie(RULES, COTURN, &cookie).await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.json);
    let token = h.machine_token(false).await;
    for body in [TURN, "", r#"{"port":3478}"#] {
        let refused = h
            .send(
                Request::builder()
                    .method("DELETE")
                    .uri(RULES)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(refused.json["error"], "Sign in to the panel to do that.");
    }
    assert!(h.platform.calls_matching("ufw_delete").is_empty());
    assert_eq!(h.platform.ufw_status().unwrap().unwrap().len(), 1);

    let ssh = TURN.replace(r#""3478","protocol":"udp""#, r#""22","protocol":"tcp""#);
    h.platform.set_ufw(Some(vec![
        serde_json::from_str(TURN).unwrap(),
        serde_json::from_str(&ssh).unwrap(),
    ]));
    let listed = h.get_with_cookie("/api/security", &cookie).await;
    let protected: Vec<&serde_json::Value> = listed.json["firewall"]["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["protected"])
        .collect();
    assert_eq!(protected, [false, true]);
    let kept = h.delete_json_with_cookie(RULES, &ssh, &cookie).await;
    assert_eq!(kept.status, StatusCode::CONFLICT, "{}", kept.json);
    assert_eq!(
        kept.json["error"],
        "That rule is Protected and cannot be removed."
    );
    let removed = h.delete_json_with_cookie(RULES, TURN, &cookie).await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.json);
    assert_eq!(removed.json["rules"].as_array().unwrap().len(), 1);
    assert_eq!(removed.json["rules"][0]["port"], "22");
    assert_eq!(removed.json["rules"][0]["protected"], true);

    h.platform.set_ufw(None);
    let off = h.delete_json_with_cookie(RULES, TURN, &cookie).await;
    assert_eq!(off.status, StatusCode::CONFLICT, "{}", off.json);
    assert_eq!(off.json["error"], "The firewall is off; turn it on first.");
}
