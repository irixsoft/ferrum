use ferrum_core::postgres::connections::{Count, QUERY, parse};
use ferrum_platform::ubuntu::PG_APPLICATION_NAME;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PASSWORD: &str = "readings-test";

fn psql(url: &str, sql: &str) -> String {
    let out = Command::new("psql")
        .args([
            url,
            "-X",
            "-q",
            "-A",
            "-t",
            "-v",
            "ON_ERROR_STOP=1",
            "-c",
            sql,
        ])
        .output()
        .expect("psql runs");
    assert!(
        out.status.success(),
        "psql failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn as_role(url: &str, role: &str) -> String {
    let (scheme, rest) = url.split_once("://").expect("a postgres:// URL");
    let rest = rest.split_once('@').map_or(rest, |(_, host)| host);
    format!("{scheme}://{role}:{PASSWORD}@{rest}")
}

fn session(url: &str, input: &str) -> Child {
    let mut child = Command::new("psql")
        .args([url, "-X", "-q"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("psql runs");
    let stdin = child.stdin.as_mut().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    stdin.flush().unwrap();
    child
}

struct Cleanup {
    url: String,
    role: String,
    sessions: Vec<Child>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for child in &mut self.sessions {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = Command::new("psql")
            .args([&self.url, "-X", "-q", "-c"])
            .arg(format!(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{0}'; DROP ROLE IF EXISTS {0};",
                self.role
            ))
            .output();
    }
}

#[test]
fn a_real_postgres_counts_idle_and_open_transaction_sessions_but_no_worker_or_ferrum_restore() {
    let Ok(url) = std::env::var("FERRUM_TEST_POSTGRES") else {
        return;
    };
    let role = format!("ferrum_readings_{}", std::process::id());
    let database = psql(&url, "SELECT current_database();").trim().to_string();
    let admin = psql(&url, "SELECT session_user;").trim().to_string();
    psql(
        &url,
        &format!("CREATE ROLE {role} LOGIN PASSWORD '{PASSWORD}';"),
    );
    let mut cleanup = Cleanup {
        url: url.clone(),
        role: role.clone(),
        sessions: Vec::new(),
    };
    let theirs = as_role(&url, &role);
    cleanup.sessions.push(session(&theirs, ""));
    cleanup.sessions.push(session(&theirs, ""));
    cleanup
        .sessions
        .push(session(&theirs, "BEGIN;\nSELECT 1;\n"));
    let separator = if theirs.contains('?') { '&' } else { '?' };
    let restore = format!("{theirs}{separator}application_name={PG_APPLICATION_NAME}");
    cleanup
        .sessions
        .push(session(&restore, "BEGIN;\nSELECT 1;\n"));

    let expected = vec![Count {
        database,
        role: role.clone(),
        busy: 1,
        idle: 2,
    }];
    let deadline = Instant::now() + Duration::from_secs(15);
    let restoring = format!(
        "SELECT count(*) FROM pg_stat_activity WHERE usename = '{role}' \
         AND application_name = '{PG_APPLICATION_NAME}' AND state = 'idle in transaction';"
    );
    while psql(&url, &restoring).trim() != "1" {
        assert!(
            Instant::now() < deadline,
            "the restore-named session never opened"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let counts = loop {
        let counts = parse(&psql(&url, QUERY));
        let ours: Vec<Count> = counts.iter().filter(|c| c.role == role).cloned().collect();
        if ours == expected || Instant::now() > deadline {
            break counts;
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    let ours: Vec<Count> = counts.iter().filter(|c| c.role == role).cloned().collect();
    assert_eq!(ours, expected);
    let workers: u32 = psql(
        &url,
        "SELECT count(*) FROM pg_stat_activity WHERE backend_type <> 'client backend';",
    )
    .trim()
    .parse()
    .unwrap();
    assert!(
        workers > 0,
        "the cluster runs background workers to leave out"
    );
    assert!(
        counts
            .iter()
            .all(|c| !c.database.is_empty() && !c.role.is_empty() && c.role != admin),
        "only client sessions other than the one counting: {counts:?}"
    );
}
