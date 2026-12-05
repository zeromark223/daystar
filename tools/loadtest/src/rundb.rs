//! Load test runs in Postgres (tables loadtest_runs and loadtest_rows, migration
//! 002_loadtest.sql), alongside the CSV. On when PGHOST is set (.env works),
//! off with --no-db. The database never gets in the way of a run: if it cannot
//! be reached the run goes on with a warning, and row writes do not hold up the bots.
//!
//!   cargo run -p loadtest --bin loadtest-runs        # recent runs
//!   cargo run -p loadtest --bin loadtest-runs 12     # the rows of run 12

use daystar::db::{self, DbPool};
use serde_json::{Map, Value};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::task::JoinHandle;

/// One row of results, keyed by the CSV column names; not measured is null.
pub type Row = Map<String, Value>;

pub struct RunMeta {
    pub name: Option<String>,
    pub command: String,
    pub target: String,
    pub runtime: String,
}

pub type Warn = Arc<dyn Fn(&str) + Send + Sync>;

pub struct RunLog {
    pub id: i64,
    pool: DbPool,
    warn: Warn,
    seq: i32,
    /// Row writes in flight, awaited before the run is closed.
    pending: Vec<JoinHandle<()>>,
    warned: Arc<AtomicBool>,
    ended: bool,
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .map(|h| h.trim().to_string())
        .unwrap_or_default()
}

impl RunLog {
    /// A new run in the database, or None when there is none (or it is unreachable).
    pub async fn open(meta: &RunMeta, warn: Warn, pool: Option<DbPool>) -> Option<RunLog> {
        let pool = pool?;
        let started = async {
            db::migrate(&pool).await?;
            let row = pool
                .get()
                .await?
                .query_one(
                    "INSERT INTO loadtest_runs (name, command, target, runtime, host) VALUES ($1, $2, $3, $4, $5) RETURNING id",
                    &[&meta.name, &meta.command, &meta.target, &meta.runtime, &hostname()],
                )
                .await?;
            Ok::<i64, db::Error>(row.get(0))
        };
        match tokio::time::timeout(std::time::Duration::from_secs(15), started).await {
            Ok(Ok(id)) => Some(RunLog { id, pool, warn, seq: 0, pending: Vec::new(), warned: Arc::new(AtomicBool::new(false)), ended: false }),
            Ok(Err(e)) => {
                warn(&format!("Database log off: {e}"));
                None
            }
            Err(_) => {
                warn("Database log off: no answer from the database in 15 s");
                None
            }
        }
    }

    /// From the environment (PGHOST); None without a database.
    pub async fn open_from_env(meta: &RunMeta, warn: Warn) -> Option<RunLog> {
        match db::pool_from_env(2, None) {
            Ok(pool) => RunLog::open(meta, warn, pool).await,
            Err(e) => {
                warn(&format!("Database log off: {e}"));
                None
            }
        }
    }

    /// One measured row; written in the background.
    pub fn row(&mut self, values: &Row) {
        self.seq += 1;
        let (pool, id, seq, warn, warned) = (self.pool.clone(), self.id, self.seq, self.warn.clone(), self.warned.clone());
        let num = |k: &str| values.get(k).and_then(Value::as_f64).unwrap_or(0.0) as i32;
        let (time_s, bots) = (num("time_s"), num("bots"));
        let verdict = values.get("verdict").and_then(Value::as_str).unwrap_or("").to_string();
        let metrics = Value::Object(values.clone());
        self.pending.push(tokio::spawn(async move {
            let write = async {
                pool.get()
                    .await?
                    .execute(
                        "INSERT INTO loadtest_rows (run_id, seq, time_s, bots, ok, verdict, metrics) VALUES ($1, $2, $3, $4, $5, $6, $7)",
                        &[&id, &seq, &time_s, &bots, &(verdict == "ok"), &verdict, &metrics],
                    )
                    .await?;
                Ok::<(), db::Error>(())
            };
            if let Err(e) = write.await
                && !warned.swap(true, Ordering::Relaxed)
            {
                warn(&format!("Database log: a row was not saved ({e})"));
            }
        }));
    }

    /// Closes the run with its outcome; safe to call twice (the first call wins).
    pub async fn end(&mut self, status: &str, summary: &str, max_ok: Option<i32>, first_fail: Option<i32>) {
        if self.ended {
            return;
        }
        self.ended = true;
        for write in self.pending.drain(..) {
            let _ = write.await;
        }
        let done = async {
            self.pool
                .get()
                .await?
                .execute(
                    "UPDATE loadtest_runs SET ended_at = now(), status = $2, summary = $3, max_ok_bots = $4, first_fail_bots = $5 WHERE id = $1",
                    &[&self.id, &status, &summary, &max_ok, &first_fail],
                )
                .await?;
            Ok::<(), db::Error>(())
        };
        if let Err(e) = done.await {
            (self.warn)(&format!("Database log: the run's end was not saved ({e})"));
        }
    }
}

// ------------------------------------------------------------ viewer

/// Columns padded to their widest cell.
pub fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let widths: Vec<usize> =
        headers.iter().enumerate().map(|(i, h)| rows.iter().map(|r| r[i].chars().count()).chain([h.len()]).max().unwrap_or(0)).collect();
    let line = |cells: Vec<&str>| cells.iter().zip(&widths).map(|(c, w)| format!("{c:<w$}")).collect::<Vec<_>>().join("  ").trim_end().to_string();
    let mut out = vec![line(headers.to_vec()), widths.iter().map(|w| "-".repeat(*w)).collect::<Vec<_>>().join("  ")];
    out.extend(rows.iter().map(|r| line(r.iter().map(String::as_str).collect())));
    out.join("\n")
}

fn or_dash(v: Option<impl ToString>) -> String {
    v.map_or("-".into(), |v| v.to_string())
}

pub async fn list_runs(pool: &DbPool) -> Result<String, db::Error> {
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT id, name, to_char(started_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI') AS started,
                    round(extract(epoch FROM ended_at - started_at) / 60)::int AS minutes,
                    status, target, runtime, max_ok_bots, first_fail_bots,
                    (SELECT count(*)::int FROM loadtest_rows r WHERE r.run_id = runs.id) AS rows
             FROM loadtest_runs runs ORDER BY started_at DESC LIMIT 25",
            &[],
        )
        .await?;
    if rows.is_empty() {
        return Ok("No load test runs in the database yet.".into());
    }
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            vec![
                r.get::<_, i64>("id").to_string(),
                r.get("started"),
                or_dash(r.get::<_, Option<i32>>("minutes")),
                r.get("status"),
                r.get::<_, Option<String>>("name").unwrap_or_default(),
                r.get("target"),
                r.get::<_, Option<String>>("runtime").unwrap_or_default(),
                r.get::<_, i32>("rows").to_string(),
                or_dash(r.get::<_, Option<i32>>("max_ok_bots")),
                or_dash(r.get::<_, Option<i32>>("first_fail_bots")),
            ]
        })
        .collect();
    Ok(table(&["id", "started (UTC)", "min", "status", "name", "target", "runtime", "rows", "ok up to", "fails at"], &cells))
}

pub async fn show_run(pool: &DbPool, id: i64) -> Result<String, db::Error> {
    let client = pool.get().await?;
    let Some(run) = client.query_opt("SELECT command, target, runtime, host, status, summary FROM loadtest_runs WHERE id = $1", &[&id]).await? else {
        return Ok(format!("No run {id}."));
    };
    let opt = |k: &str| run.get::<_, Option<String>>(k).unwrap_or("?".into());
    let mut out = format!("Run {id}: {}\n  {} ({}) from {}, {}\n", run.get::<_, String>("command"), run.get::<_, String>("target"), opt("runtime"), opt("host"), run.get::<_, String>("status"));
    if let Some(s) = run.get::<_, Option<String>>("summary") {
        out += &format!("  {s}\n");
    }
    let rows = client.query("SELECT time_s, bots, verdict, metrics FROM loadtest_rows WHERE run_id = $1 ORDER BY seq", &[&id]).await?;
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let m: Value = r.get("metrics");
            let f = |k: &str| m.get(k).and_then(Value::as_f64);
            vec![
                r.get::<_, i32>("time_s").to_string(),
                r.get::<_, i32>("bots").to_string(),
                or_dash(f("srv_cpu").map(|c| format!("{}%", (c * 100.0).round()))),
                or_dash(f("out_mbps")),
                or_dash(f("loop_p99_ms")),
                or_dash(f("late_p99_ms")),
                or_dash(f("move_p99_ms")),
                or_dash(f("voice_p99_ms")),
                or_dash(f("join_p99_ms")),
                or_dash(f("rss_mb")),
                r.get("verdict"),
            ]
        })
        .collect();
    out += &table(&["t s", "bots", "srv CPU", "out Mbps", "loop p99", "late p99", "move p99", "voice p99", "join p99", "RSS MB", "verdict"], &cells);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use daystar::db::TestDb;
    use serde_json::json;

    fn meta() -> RunMeta {
        RunMeta { name: Some("smoke".into()), command: "loadtest --steps 50".into(), target: "ws://x/ws".into(), runtime: "rust".into() }
    }

    fn row(v: Value) -> Row {
        v.as_object().unwrap().clone()
    }

    #[tokio::test]
    async fn a_run_its_rows_and_its_outcome() {
        let Some(db) = TestDb::create(true).await else { return };
        let warnings = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let w = warnings.clone();
        let mut log = RunLog::open(&meta(), Arc::new(move |t| w.lock().unwrap().push(t.into())), Some(db.pool.clone())).await.unwrap();
        log.row(&row(json!({ "time_s": 7, "bots": 50, "loop_p99_ms": 2.4, "voice_p99_ms": null, "verdict": "ok" })));
        log.row(&row(json!({ "time_s": 13, "bots": 100, "loop_p99_ms": 61, "voice_p99_ms": 140, "verdict": "FAIL (loop p99)" })));
        log.end("done", "Summary: last row meeting every target at 50 bots", Some(50), Some(100)).await;
        log.end("failed", "ignored: the first end wins", None, None).await;

        let c = db.pool.get().await.unwrap();
        let run = c.query_one("SELECT status, name, max_ok_bots, first_fail_bots, ended_at IS NOT NULL FROM loadtest_runs WHERE id = $1", &[&log.id]).await.unwrap();
        assert_eq!(run.get::<_, String>(0), "done");
        assert_eq!(run.get::<_, String>(1), "smoke");
        assert_eq!((run.get::<_, i32>(2), run.get::<_, i32>(3), run.get::<_, bool>(4)), (50, 100, true));
        let rows = c.query("SELECT seq, bots, ok, metrics FROM loadtest_rows WHERE run_id = $1 ORDER BY seq", &[&log.id]).await.unwrap();
        let summary: Vec<(i32, i32, bool)> = rows.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect();
        assert_eq!(summary, [(1, 50, true), (2, 100, false)]);
        assert_eq!(rows[0].get::<_, Value>(3)["voice_p99_ms"], Value::Null);
        assert_eq!(rows[1].get::<_, Value>(3)["loop_p99_ms"], json!(61));
        assert!(warnings.lock().unwrap().is_empty());
        assert!(show_run(&db.pool, log.id).await.unwrap().contains("FAIL (loop p99)"));
        drop(c);
        db.drop().await;
    }

    #[tokio::test]
    async fn no_database_or_an_unreachable_one_never_stops_the_run() {
        assert!(RunLog::open(&meta(), Arc::new(|_| {}), None).await.is_none());
        let mut cfg = deadpool_postgres::Config::new();
        cfg.host = Some("127.0.0.1".into());
        cfg.port = Some(1);
        cfg.connect_timeout = Some(std::time::Duration::from_secs(2));
        let unreachable = cfg.create_pool(Some(deadpool_postgres::Runtime::Tokio1), tokio_postgres::NoTls).unwrap();
        let warnings = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let w = warnings.clone();
        assert!(RunLog::open(&meta(), Arc::new(move |t| w.lock().unwrap().push(t.into())), Some(unreachable)).await.is_none());
        assert!(warnings.lock().unwrap()[0].starts_with("Database log off"));
    }
}
