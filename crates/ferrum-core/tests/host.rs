use ferrum_core::release::HostRelease;
use ferrum_core::security::{SecurityError, bans, firewall};
use ferrum_core::state::State;
use ferrum_core::upgrade;
use ferrum_platform::ubuntu::{
    FAIL2BAN_JAIL_LOCAL, FAIL2BAN_PURGE_LOCAL, FERRUM_APT_REPOS, NETFILTER_PERSISTENT_UNIT,
    NGINX_LOG_DIR, PGDG_KEY_URL, REDIS_KEY_URL, RULES_V4, RULES_V6, apt_list_path,
    apt_sources_path, nginx_repo_line, pgdg_repo_line, redis_repo_line,
};
use ferrum_platform::{
    Direction, FirewallRule, IpVersion, Platform, RuleAction, Ubuntu, known_release,
};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const NGINX_KEY_URL: &str = "https://nginx.org/keys/nginx_signing.key";

const BLOCKING_RULES_V4: &str = "\
*filter
:INPUT ACCEPT [0:0]
:FORWARD ACCEPT [0:0]
:OUTPUT ACCEPT [0:0]
-A INPUT -m state --state RELATED,ESTABLISHED -j ACCEPT
-A INPUT -i lo -j ACCEPT
-A INPUT -p tcp -m state --state NEW -m tcp --dport 22 -j ACCEPT
-A INPUT -j REJECT --reject-with icmp-host-prohibited
COMMIT
";

fn enabled() -> bool {
    std::env::var_os("FERRUM_HOST_TESTS").is_some_and(|v| !v.is_empty())
}

fn run(argv: &[&str]) -> String {
    let out = Command::new(argv[0])
        .args(&argv[1..])
        .output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", argv.join(" ")));
    assert!(
        out.status.success(),
        "{} exited with {:?}\nstdout:\n{}\nstderr:\n{}",
        argv.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8(out.stdout).expect("command stdout is valid utf-8")
}

fn reset_ufw() {
    if !Ubuntu.installed_packages(&["ufw"]).unwrap().is_empty() {
        run(&["ufw", "--force", "reset"]);
    }
    Ubuntu.remove_file(Path::new(RULES_V4)).unwrap();
    Ubuntu.remove_file(Path::new(RULES_V6)).unwrap();
}

fn rule(
    port: &str,
    protocol: Option<&str>,
    from: &str,
    action: RuleAction,
    direction: Direction,
    ip: IpVersion,
    note: Option<&str>,
) -> FirewallRule {
    FirewallRule {
        port: port.into(),
        protocol: protocol.map(str::to_string),
        destination: None,
        from: from.into(),
        action,
        direction,
        ip,
        note: note.map(str::to_string),
        log: None,
    }
}

fn remove_ferrum_apt_sources() {
    for name in FERRUM_APT_REPOS {
        let _ = Ubuntu.remove_file(&apt_list_path(name));
        let _ = Ubuntu.remove_file(&apt_sources_path(name));
    }
}

struct CleanAptSources;

impl CleanAptSources {
    fn new() -> Self {
        remove_ferrum_apt_sources();
        Self
    }
}

impl Drop for CleanAptSources {
    fn drop(&mut self) {
        remove_ferrum_apt_sources();
        let _ = Ubuntu.apt_update();
    }
}

struct CleanPersistedRules;

impl Drop for CleanPersistedRules {
    fn drop(&mut self) {
        let _ = Ubuntu.remove_file(Path::new(RULES_V4));
        let _ = Ubuntu.remove_file(Path::new(RULES_V6));
    }
}

fn disabled_sources(uri: &str, suite: &str, component: &str) -> String {
    format!(
        "# disabled on upgrade to resolute\nTypes: deb\nURIs: {uri}\nSuites: {suite}\nComponents: {component}\nEnabled: no\n"
    )
}

#[test]
fn ufw_rules_round_trip_through_add_status_and_remove() {
    if !enabled() {
        return;
    }
    reset_ufw();
    firewall::enable(&Ubuntu).unwrap();

    firewall::add(
        &Ubuntu,
        &firewall::NewRule {
            port: "3478".into(),
            protocol: firewall::Protocol::Both,
            from: String::new(),
            note: "coturn".into(),
        },
    )
    .unwrap();
    firewall::add(
        &Ubuntu,
        &firewall::NewRule {
            port: "49160:49200".into(),
            protocol: firewall::Protocol::Udp,
            from: "Anywhere".into(),
            note: String::new(),
        },
    )
    .unwrap();
    firewall::add(
        &Ubuntu,
        &firewall::NewRule {
            port: "8080".into(),
            protocol: firewall::Protocol::Tcp,
            from: "203.0.113.0/24".into(),
            note: "office".into(),
        },
    )
    .unwrap();
    firewall::add(
        &Ubuntu,
        &firewall::NewRule {
            port: "8080".into(),
            protocol: firewall::Protocol::Tcp,
            from: "2001:db8::/32".into(),
            note: String::new(),
        },
    )
    .unwrap();

    run(&["ufw", "deny", "out", "25/tcp"]);
    run(&["ufw", "deny", "in", "from", "198.51.100.7"]);
    run(&[
        "ufw", "allow", "in", "proto", "tcp", "from", "::/0", "to", "::/0", "port", "9091",
    ]);
    run(&["ufw", "allow", "5353/tcp"]);
    run(&["ufw", "allow", "5353/udp"]);

    let raw = run(&["ufw", "status", "verbose"]);
    if let Ok(dir) = std::env::var("FERRUM_HOST_ARTIFACTS") {
        let dir = Path::new(&dir);
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("ufw-status-verbose.txt"), &raw).unwrap();
    }

    let protected = vec![
        rule(
            "22",
            Some("tcp"),
            "Anywhere",
            RuleAction::Allow,
            Direction::In,
            IpVersion::Both,
            None,
        ),
        rule(
            "80",
            Some("tcp"),
            "Anywhere",
            RuleAction::Allow,
            Direction::In,
            IpVersion::Both,
            None,
        ),
        rule(
            "443",
            Some("tcp"),
            "Anywhere",
            RuleAction::Allow,
            Direction::In,
            IpVersion::Both,
            None,
        ),
    ];
    let added = vec![
        rule(
            "3478",
            Some("tcp"),
            "Anywhere",
            RuleAction::Allow,
            Direction::In,
            IpVersion::Both,
            Some("coturn"),
        ),
        rule(
            "3478",
            Some("udp"),
            "Anywhere",
            RuleAction::Allow,
            Direction::In,
            IpVersion::Both,
            Some("coturn"),
        ),
        rule(
            "49160:49200",
            Some("udp"),
            "Anywhere",
            RuleAction::Allow,
            Direction::In,
            IpVersion::Both,
            None,
        ),
        rule(
            "8080",
            Some("tcp"),
            "203.0.113.0/24",
            RuleAction::Allow,
            Direction::In,
            IpVersion::V4,
            Some("office"),
        ),
        rule(
            "8080",
            Some("tcp"),
            "2001:db8::/32",
            RuleAction::Allow,
            Direction::In,
            IpVersion::V6,
            None,
        ),
        rule(
            "25",
            Some("tcp"),
            "Anywhere",
            RuleAction::Deny,
            Direction::Out,
            IpVersion::Both,
            None,
        ),
        rule(
            "Anywhere",
            None,
            "198.51.100.7",
            RuleAction::Deny,
            Direction::In,
            IpVersion::V4,
            None,
        ),
        rule(
            "9091",
            Some("tcp"),
            "Anywhere",
            RuleAction::Allow,
            Direction::In,
            IpVersion::V6,
            None,
        ),
        rule(
            "5353",
            Some("tcp"),
            "Anywhere",
            RuleAction::Allow,
            Direction::In,
            IpVersion::Both,
            None,
        ),
        rule(
            "5353",
            Some("udp"),
            "Anywhere",
            RuleAction::Allow,
            Direction::In,
            IpVersion::Both,
            None,
        ),
    ];

    let held = Ubuntu
        .ufw_status()
        .unwrap()
        .expect("ufw should be active after enable");
    let mut expected = protected.clone();
    expected.extend(added.clone());
    assert_eq!(
        held.len(),
        expected.len(),
        "raw:\n{raw}\nparsed:\n{held:#?}"
    );
    for want in &expected {
        assert!(
            held.contains(want),
            "missing expected rule {want:#?}\nraw:\n{raw}\nparsed:\n{held:#?}"
        );
    }

    let sshd = Ubuntu.sshd_effective().unwrap();
    let view = firewall::status(&Ubuntu, sshd).unwrap();
    assert!(view.enabled);
    for r in &view.rules {
        let should_be_protected = protected.iter().any(|p| p.same_rule(&r.rule));
        assert_eq!(
            r.protected, should_be_protected,
            "unexpected protected flag on {:#?}",
            r.rule
        );
    }

    let err = firewall::remove(&Ubuntu, &protected[0]).unwrap_err();
    assert!(matches!(
        err.downcast_ref::<SecurityError>(),
        Some(SecurityError::Protected)
    ));

    let after_turn_tcp = firewall::remove(&Ubuntu, &added[0]).unwrap();
    assert!(
        !after_turn_tcp
            .rules
            .iter()
            .any(|r| r.rule.same_rule(&added[0]))
    );
    assert!(
        after_turn_tcp
            .rules
            .iter()
            .any(|r| r.rule.same_rule(&added[1]))
    );

    let after_v4_8080 = firewall::remove(&Ubuntu, &added[3]).unwrap();
    assert!(
        !after_v4_8080
            .rules
            .iter()
            .any(|r| r.rule.same_rule(&added[3]))
    );
    assert!(
        after_v4_8080
            .rules
            .iter()
            .any(|r| r.rule.same_rule(&added[4]))
    );

    let after_mdns_tcp = firewall::remove(&Ubuntu, &added[8]).unwrap();
    assert!(
        !after_mdns_tcp
            .rules
            .iter()
            .any(|r| r.rule.same_rule(&added[8]))
    );
    assert!(
        after_mdns_tcp
            .rules
            .iter()
            .any(|r| r.rule.same_rule(&added[9]))
    );

    for idx in [1, 2, 4, 5, 6, 7, 9] {
        firewall::remove(&Ubuntu, &added[idx]).unwrap();
    }

    let remaining = Ubuntu.ufw_status().unwrap().expect("ufw stays active");
    assert_eq!(remaining, protected);

    let after_raw = run(&["ufw", "status", "verbose"]);
    for removed in [
        "3478",
        "49160:49200",
        "8080",
        "25/tcp",
        "198.51.100.7",
        "9091",
        "5353",
    ] {
        assert!(
            !after_raw.contains(removed),
            "leftover ufw row for {removed}:\n{after_raw}"
        );
    }
}

#[test]
fn enabling_the_firewall_with_netfilter_persistent_installed_finishes_and_ufw_is_active() {
    if !enabled() {
        return;
    }
    let _cleanup = CleanPersistedRules;
    reset_ufw();
    if !Ubuntu.installed_packages(&["ufw"]).unwrap().is_empty() {
        Ubuntu.remove_packages(&["ufw"]).unwrap();
    }
    Ubuntu
        .install_packages(&[NETFILTER_PERSISTENT_UNIT])
        .unwrap();
    assert_eq!(
        Ubuntu
            .installed_packages(&[NETFILTER_PERSISTENT_UNIT])
            .unwrap(),
        vec![NETFILTER_PERSISTENT_UNIT]
    );

    // ufw 0.36.2+ (24.04+) breaks and removes netfilter-persistent; 22.04 keeps it and would invoke systemctl without systemd.
    let removes_netfilter_persistent = HostRelease::detect(&Ubuntu).codename != "jammy";
    if removes_netfilter_persistent {
        Ubuntu
            .write_file(Path::new(RULES_V4), BLOCKING_RULES_V4, 0o644)
            .unwrap();
    }

    firewall::enable(&Ubuntu).unwrap();

    let rules = Ubuntu
        .ufw_status()
        .unwrap()
        .expect("ufw should be active after enable");
    for port in ["22", "80", "443"] {
        assert!(
            rules.iter().any(|r| r.port == port
                && r.protocol.as_deref() == Some("tcp")
                && r.from == "Anywhere"
                && r.ip == IpVersion::Both),
            "missing {port}/tcp in {rules:#?}"
        );
    }
    if removes_netfilter_persistent {
        assert!(
            Ubuntu
                .installed_packages(&[NETFILTER_PERSISTENT_UNIT])
                .unwrap()
                .is_empty(),
            "installing ufw should have removed netfilter-persistent"
        );
    }
}

#[test]
fn default_jail_file_passes_fail2ban_check_and_nginx_jails_read_log_files() {
    if !enabled() {
        return;
    }
    let error_log = Path::new(NGINX_LOG_DIR).join("error.log");
    Ubuntu.make_dirs(Path::new(NGINX_LOG_DIR), 0o755).unwrap();
    Ubuntu.ensure_log_file(&error_log).unwrap();
    Ubuntu.remove_file(Path::new(FAIL2BAN_JAIL_LOCAL)).unwrap();
    Ubuntu.remove_file(Path::new(FAIL2BAN_PURGE_LOCAL)).unwrap();

    let applied = bans::apply(&Ubuntu, &bans::Settings::default(), &[]).unwrap();
    assert!(applied.changed);
    assert!(Ubuntu.file_exists(Path::new(FAIL2BAN_JAIL_LOCAL)));
    assert!(Ubuntu.file_exists(Path::new(FAIL2BAN_PURGE_LOCAL)));
    Ubuntu.fail2ban_check().unwrap();

    let dump = run(&["fail2ban-client", "-d"]);
    assert!(
        dump.contains("['set', 'dbpurgeage', '1w']"),
        "missing dbpurgeage in fail2ban dump:\n{dump}"
    );
    assert!(
        dump.contains("['add', 'sshd', 'systemd']"),
        "sshd should use systemd backend:\n{dump}"
    );
    assert!(
        !dump.contains("['add', 'recidive'"),
        "recidive jail should not be enabled:\n{dump}"
    );
    for jail in &bans::JAILS[1..] {
        assert!(
            dump.contains(&format!("['add', '{jail}', 'auto']")),
            "{jail} should use auto backend:\n{dump}"
        );
        assert!(
            !dump.contains(&format!("['add', '{jail}', 'systemd']")),
            "{jail} must not use systemd backend:\n{dump}"
        );
        assert!(
            dump.contains(&format!(
                "['set', '{jail}', 'addlogpath', '{}'",
                error_log.display()
            )),
            "{jail} should read {}:\n{dump}",
            error_log.display()
        );
    }
}

#[test]
fn ferrum_apt_sources_pass_apt_get_update_on_this_release() {
    if !enabled() {
        return;
    }
    let _clean = CleanAptSources::new();
    let release = HostRelease::detect(&Ubuntu)
        .known
        .expect("container release should be known");

    Ubuntu.fetch_apt_key("nginx", NGINX_KEY_URL).unwrap();
    Ubuntu
        .write_apt_source("nginx", &nginx_repo_line(release.codename))
        .unwrap();
    Ubuntu.fetch_apt_key("pgdg", PGDG_KEY_URL).unwrap();
    Ubuntu
        .write_apt_source("pgdg", &pgdg_repo_line(release.codename))
        .unwrap();
    Ubuntu.fetch_apt_key("redis", REDIS_KEY_URL).unwrap();
    Ubuntu
        .write_apt_source("redis", &redis_repo_line(release.codename))
        .unwrap();

    let sources = Ubuntu.apt_sources().unwrap();
    assert_eq!(sources.len(), 3, "{sources:#?}");
    for (name, suite) in [
        ("nginx", release.codename.to_string()),
        ("pgdg", format!("{}-pgdg", release.codename)),
        ("redis", release.codename.to_string()),
    ] {
        let source = sources
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("missing source {name}: {sources:#?}"));
        assert!(source.enabled, "{source:#?}");
        assert_eq!(source.suite.as_deref(), Some(suite.as_str()), "{source:#?}");
        assert!(source.signed_by.is_some(), "{source:#?}");
    }

    Ubuntu.apt_update().unwrap();
}

#[tokio::test]
async fn upgrade_source_steps_repair_disabled_sources_and_update_against_resolute() {
    if !enabled() {
        return;
    }
    if HostRelease::detect(&Ubuntu).codename != "noble" {
        return;
    }
    let _clean = CleanAptSources::new();

    Ubuntu.fetch_apt_key("nginx", NGINX_KEY_URL).unwrap();
    Ubuntu.fetch_apt_key("pgdg", PGDG_KEY_URL).unwrap();
    Ubuntu.fetch_apt_key("redis", REDIS_KEY_URL).unwrap();

    Ubuntu
        .write_file(
            &apt_sources_path("nginx"),
            &disabled_sources("https://nginx.org/packages/ubuntu", "noble", "nginx"),
            0o644,
        )
        .unwrap();
    Ubuntu
        .write_file(
            &apt_sources_path("pgdg"),
            &disabled_sources(
                "https://apt.postgresql.org/pub/repos/apt",
                "noble-pgdg",
                "main",
            ),
            0o644,
        )
        .unwrap();
    Ubuntu
        .write_file(
            &apt_sources_path("redis"),
            &disabled_sources("https://packages.redis.io/deb", "noble", "main"),
            0o644,
        )
        .unwrap();

    let before = Ubuntu.apt_sources().unwrap();
    assert_eq!(before.len(), 3, "{before:#?}");
    assert!(
        before.iter().all(|s| !s.enabled && s.signed_by.is_none()),
        "{before:#?}"
    );

    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path()).await.unwrap();
    let resolute = known_release("resolute").unwrap();
    let platform: Arc<dyn Platform> = Arc::new(Ubuntu);

    for step in [
        upgrade::Step::NginxSource,
        upgrade::Step::PostgresSource,
        upgrade::Step::RedisSource,
        upgrade::Step::BrokenSourceLines,
    ] {
        upgrade::step(&state, platform.clone(), resolute, step)
            .await
            .unwrap();
    }

    for name in FERRUM_APT_REPOS {
        assert!(
            !Ubuntu.file_exists(&apt_sources_path(name)),
            "{name}.sources should be removed"
        );
        assert!(
            Ubuntu.file_exists(&apt_list_path(name)),
            "{name}.list should be written"
        );
    }

    let after = Ubuntu.apt_sources().unwrap();
    assert_eq!(after.len(), 3, "{after:#?}");
    for (name, suite) in [
        ("nginx", "resolute"),
        ("pgdg", "resolute-pgdg"),
        ("redis", "resolute"),
    ] {
        let source = after
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("missing source {name}: {after:#?}"));
        assert!(source.enabled, "{source:#?}");
        assert_eq!(source.suite.as_deref(), Some(suite), "{source:#?}");
        assert!(source.signed_by.is_some(), "{source:#?}");
    }

    let lists = Ubuntu.list_dir(Path::new("/var/lib/apt/lists")).unwrap();
    for needle in [
        "nginx.org_packages_ubuntu_dists_resolute_InRelease",
        "apt.postgresql.org_pub_repos_apt_dists_resolute-pgdg_InRelease",
        "packages.redis.io_deb_dists_resolute_InRelease",
    ] {
        assert!(
            lists.iter().any(|entry| entry == needle),
            "missing apt list {needle} in {lists:#?}"
        );
    }
}
