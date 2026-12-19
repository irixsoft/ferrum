use super::MAINTENANCE_DB;
use crate::metrics::{self, POINTS};
use crate::state::State;
use ferrum_platform::Platform;
use serde::Serialize;

/// Client connections other than Ferrum's own, one row per `database|role|state|count`.
pub const QUERY: &str = "SELECT datname, usename, state, count(*) FROM pg_stat_activity \
     WHERE backend_type = 'client backend' AND usename <> session_user \
     AND application_name <> 'ferrum' \
     GROUP BY datname, usename, state;\n";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Count {
    pub database: String,
    pub role: String,
    pub busy: u32,
    pub idle: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reading {
    pub at: i64,
    pub busy: u32,
    pub idle: u32,
}

/// `QUERY`'s output under psql's `-A -t`; a connection is idle only in state `idle`.
pub fn parse(output: &str) -> Vec<Count> {
    let mut out: Vec<Count> = Vec::new();
    for line in output.lines() {
        let parts: Vec<&str> = line.split('|').collect();
        let [database, role, state, n] = parts[..] else {
            continue;
        };
        let Ok(n) = n.trim().parse::<u32>() else {
            continue;
        };
        let i = match out
            .iter()
            .position(|c| c.database == database && c.role == role)
        {
            Some(i) => i,
            None => {
                out.push(Count {
                    database: database.to_string(),
                    role: role.to_string(),
                    busy: 0,
                    idle: 0,
                });
                out.len() - 1
            }
        };
        if state == "idle" {
            out[i].idle += n;
        } else {
            out[i].busy += n;
        }
    }
    out
}

pub fn now(platform: &dyn Platform) -> anyhow::Result<Vec<Count>> {
    Ok(parse(&platform.postgres_sql(MAINTENANCE_DB, QUERY)?))
}

/// One reading for every database and role Ferrum manages, zeros included; other roles are left out.
pub async fn record(state: &State, at: i64, counts: &[Count]) -> anyhow::Result<()> {
    let managed = sqlx::query!(
        r#"SELECT d.id AS "id!", d.name AS "database!", r.name AS "role!"
           FROM databases d JOIN database_roles r ON r.database_id = d.id"#
    )
    .fetch_all(&state.pool)
    .await?;
    let mut tx = state.pool.begin().await?;
    for m in managed {
        let (busy, idle) = counts
            .iter()
            .find(|c| c.database == m.database && c.role == m.role)
            .map_or((0, 0), |c| (c.busy, c.idle));
        sqlx::query!(
            "INSERT OR IGNORE INTO connection_readings (at, database_id, role, busy, idle)
             SELECT ?, database_id, name, ?, ? FROM database_roles WHERE database_id = ? AND name = ?",
            at,
            busy,
            idle,
            m.id,
            m.role
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Oldest first, from `since` (Unix seconds) on.
pub async fn readings(
    state: &State,
    database_id: &str,
    role: &str,
    since: i64,
) -> anyhow::Result<Vec<Reading>> {
    Ok(sqlx::query_as!(
        Reading,
        r#"SELECT at AS "at!: i64", busy AS "busy!: u32", idle AS "idle!: u32"
           FROM connection_readings WHERE database_id = ? AND role = ? AND at >= ? ORDER BY at"#,
        database_id,
        role,
        since
    )
    .fetch_all(&state.pool)
    .await?)
}

/// `readings` oldest first; per slice of the chart's `since_secs` before `now`, the one with the
/// largest busy + idle, dated at the slice's start.
pub fn peaks(readings: &[Reading], now: i64, since_secs: u64) -> Vec<Reading> {
    let slice = metrics::slice(since_secs, POINTS);
    let from = (now - since_secs as i64).div_euclid(slice) * slice + slice;
    let mut out: Vec<Reading> = Vec::new();
    for r in readings.iter().filter(|r| r.at >= from) {
        let at = r.at.div_euclid(slice) * slice;
        match out.last_mut() {
            Some(last) if last.at == at => {
                if r.busy + r.idle > last.busy + last.idle {
                    last.busy = r.busy;
                    last.idle = r.idle;
                }
            }
            _ => out.push(Reading { at, ..r.clone() }),
        }
    }
    out
}

pub async fn chart(
    state: &State,
    database_id: &str,
    role: &str,
    since_secs: u64,
) -> anyhow::Result<Vec<Reading>> {
    let now = metrics::now();
    let found = readings(state, database_id, role, now - since_secs as i64).await?;
    Ok(peaks(&found, now, since_secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::tests::state;
    use crate::metrics::RETENTION;
    use crate::postgres::{self, NewRole, roles, tests::new};
    use ferrum_platform::FakePlatform;

    #[test]
    fn idle_is_the_only_state_that_is_not_busy() {
        let p = FakePlatform::new();
        p.answer_sql(
            "pg_stat_activity",
            "ledger_prod|ledger_prod|active|1\n\
             ledger_prod|ledger_prod|idle|1\n\
             ledger_prod|ledger_prod|idle in transaction|1\n\
             ledger_prod|ledger_prod|idle in transaction (aborted)|1\n\
             ledger_prod|ledger_prod|fastpath function call|1\n",
        );
        assert_eq!(
            now(&p).unwrap(),
            vec![Count {
                database: "ledger_prod".into(),
                role: "ledger_prod".into(),
                busy: 4,
                idle: 1,
            }]
        );
        assert_eq!(p.calls_matching("postgres_sql postgres SELECT").len(), 1);
    }

    const WEEK: u64 = 7 * 24 * 60 * 60;

    fn reading(at: i64, busy: u32, idle: u32) -> Reading {
        Reading { at, busy, idle }
    }

    #[test]
    fn a_seven_day_point_is_the_busiest_reading_in_its_slice_not_the_average() {
        let slice = 28 * 60;
        let now = 1_800_000_000 / slice * slice;
        let start = now - 10 * slice;
        let mut found: Vec<Reading> = (0..slice / 10)
            .map(|i| reading(start + i * 10, 0, 2))
            .collect();
        found[57] = reading(start + 570, 1, 19);
        found.push(reading(start + slice, 0, 2));
        assert_eq!(
            peaks(&found, now, WEEK),
            vec![reading(start, 1, 19), reading(start + slice, 0, 2)]
        );
    }

    #[test]
    fn seven_days_of_ten_second_readings_make_no_more_points_than_the_metric_charts() {
        let now = 1_800_000_123;
        let found: Vec<Reading> = (0..=(WEEK as i64 / 10))
            .map(|i| reading(now - WEEK as i64 + i * 10, 0, 2))
            .collect();
        let points = peaks(&found, now, WEEK);
        assert!(points.len() <= POINTS, "{}", points.len());
        assert!(points.len() >= POINTS - 1, "{}", points.len());
    }

    async fn reading_at(state: &State, at: i64, database_id: &str, role: &str) {
        sqlx::query!(
            "INSERT INTO connection_readings (at, database_id, role, busy, idle) VALUES (?, ?, ?, 0, 0)",
            at,
            database_id,
            role
        )
        .execute(&state.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_prune_deletes_a_reading_once_it_is_seven_days_old() {
        let (_d, state) = state().await;
        let week = RETENTION.as_secs() as i64;
        let kept = metrics::now() - week + 3600;
        reading_at(&state, kept, "db", "role").await;
        reading_at(&state, metrics::now() - week - 60, "db", "role").await;
        metrics::prune(&state).await.unwrap();
        let left = readings(&state, "db", "role", 0).await.unwrap();
        assert_eq!(left.iter().map(|r| r.at).collect::<Vec<_>>(), vec![kept]);
    }

    #[tokio::test]
    async fn readings_go_with_their_database_or_their_role() {
        let (_d, state) = state().await;
        let p = FakePlatform::new();
        let ledger = postgres::create(&state, &p, new("ledger_prod"))
            .await
            .unwrap();
        roles::create(
            &state,
            &p,
            &ledger,
            NewRole {
                name: "app".into(),
                ..NewRole::default()
            },
        )
        .await
        .unwrap();
        let docs = postgres::create(&state, &p, new("docs_prod"))
            .await
            .unwrap();
        record(&state, 100, &[]).await.unwrap();
        let count = |db: &str, role: &str| {
            let (state, db, role) = (state.clone(), db.to_string(), role.to_string());
            async move { readings(&state, &db, &role, 0).await.unwrap().len() }
        };
        assert_eq!(count(&ledger.id, "ledger_prod_app").await, 1);

        let ledger = postgres::by_id(&state, &ledger.id).await.unwrap().unwrap();
        roles::remove(&state, &p, &ledger, "app").await.unwrap();
        assert_eq!(count(&ledger.id, "ledger_prod_app").await, 0);
        assert_eq!(count(&ledger.id, "ledger_prod").await, 1);

        postgres::delete(&state, &p, "ledger_prod").await.unwrap();
        assert_eq!(count(&ledger.id, "ledger_prod").await, 0);
        assert_eq!(count(&docs.id, "docs_prod").await, 1);
    }
}
