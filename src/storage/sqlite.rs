//! SQLite storage compatible with ResearchBuddy's local state database.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::domain::{RunRecord, RunRuntimeRecord, RunStatus, UrlRecord, UrlStatus};

#[derive(Debug, Clone)]
pub struct Storage {
    db_path: PathBuf,
}

impl Storage {
    pub fn new(db_path: impl Into<PathBuf>) -> Self {
        Self {
            db_path: db_path.into(),
        }
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn open(&self) -> Result<Connection> {
        if let Some(parent) = self.db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create database dir {}", parent.display()))?;
        }
        let conn = Connection::open(&self.db_path)
            .with_context(|| format!("failed to open sqlite db {}", self.db_path.display()))?;
        conn.busy_timeout(Duration::from_secs(10))?;
        Ok(conn)
    }

    pub fn init_db(&self) -> Result<()> {
        let conn = self.open()?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS runs (
                run_id TEXT PRIMARY KEY,
                prompt TEXT NOT NULL,
                created_at TEXT NOT NULL,
                status TEXT NOT NULL,
                max_urls INTEGER NOT NULL,
                max_agents INTEGER NOT NULL,
                headful INTEGER NOT NULL,
                output_dir TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS urls (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id TEXT NOT NULL,
                url TEXT NOT NULL,
                title TEXT,
                source_query TEXT NOT NULL,
                status TEXT NOT NULL,
                html_path TEXT,
                markdown_path TEXT,
                error TEXT,
                fetched_at TEXT,
                UNIQUE(run_id, url)
            );

            CREATE TABLE IF NOT EXISTS current_run (
                scope TEXT PRIMARY KEY,
                run_id TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS run_runtime (
                run_id TEXT PRIMARY KEY,
                pid INTEGER,
                log_path TEXT,
                started_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                finished_at TEXT,
                exit_code INTEGER
            );
            ",
        )
        .context("failed to initialize sqlite schema")?;
        Ok(())
    }

    /// Atomically verify no other live `in_progress` run exists and admit this run.
    ///
    /// Acquires a SQLite `BEGIN IMMEDIATE` write lock across processes so two simultaneous
    /// `researchbuddy start` invocations cannot both observe an empty active set.
    /// Returns `Ok(Some((live_run_id, live_pid)))` when blocked, or `Ok(None)` when admitted.
    pub fn admit_start_run<F>(
        &self,
        run: &RunRecord,
        runtime: &RunRuntimeRecord,
        scope: &str,
        is_pid_alive: F,
    ) -> Result<Option<(String, u32)>>
    where
        F: Fn(u32) -> bool,
    {
        self.init_db()?;
        let mut conn = self.open()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare(
                "SELECT r.run_id, rt.pid
                 FROM runs r
                 INNER JOIN run_runtime rt ON r.run_id = rt.run_id
                 WHERE r.status = ?1
                 ORDER BY r.created_at DESC",
            )?;
            let mut rows = stmt.query(params![RunStatus::InProgress.as_str()])?;
            while let Some(row) = rows.next()? {
                let existing_id: String = row.get(0)?;
                let existing_pid: Option<i64> = row.get(1)?;
                if let Some(pid) = existing_pid.and_then(|p| u32::try_from(p).ok()) {
                    if is_pid_alive(pid) {
                        return Ok(Some((existing_id, pid)));
                    }
                }
            }
        }

        create_run_on(&tx, run)?;
        set_current_run_id_on(&tx, &run.run_id, scope)?;
        upsert_run_runtime_on(&tx, runtime)?;
        tx.commit()?;
        Ok(None)
    }

    pub fn create_run(&self, run: &RunRecord) -> Result<()> {
        let conn = self.open()?;
        create_run_on(&conn, run)
    }

    pub fn fetch_run(&self, run_id: &str) -> Result<Option<RunRecord>> {
        let conn = self.open()?;
        let mut stmt = conn.prepare(
            "SELECT run_id, prompt, created_at, status, max_urls, max_agents, headful, output_dir
             FROM runs WHERE run_id = ?1",
        )?;
        stmt.query_row(params![run_id], map_run_row)
            .optional()
            .map_err(Into::into)
    }

    pub fn list_runs(&self, limit: usize) -> Result<Vec<RunRecord>> {
        let conn = self.open()?;
        let mut stmt = conn.prepare(
            "SELECT run_id, prompt, created_at, status, max_urls, max_agents, headful, output_dir
             FROM runs ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], map_run_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_in_progress_runs(&self) -> Result<Vec<RunRecord>> {
        let conn = self.open()?;
        let mut stmt = conn.prepare(
            "SELECT run_id, prompt, created_at, status, max_urls, max_agents, headful, output_dir
             FROM runs WHERE status = ?1 ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![RunStatus::InProgress.as_str()], map_run_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn update_run_status(&self, run_id: &str, status: RunStatus) -> Result<()> {
        let conn = self.open()?;
        conn.execute(
            "UPDATE runs SET status = ?1 WHERE run_id = ?2",
            params![status.as_str(), run_id],
        )?;
        Ok(())
    }

    pub fn set_current_run_id(&self, run_id: &str, scope: &str) -> Result<()> {
        self.init_db()?;
        let conn = self.open()?;
        set_current_run_id_on(&conn, run_id, scope)
    }

    pub fn fetch_current_run_id(&self, scope: &str) -> Result<Option<String>> {
        self.init_db()?;
        let conn = self.open()?;
        conn.query_row(
            "SELECT run_id FROM current_run WHERE scope = ?1",
            params![scope],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn upsert_run_runtime(&self, runtime: &RunRuntimeRecord) -> Result<()> {
        self.init_db()?;
        let conn = self.open()?;
        upsert_run_runtime_on(&conn, runtime)
    }

    pub fn fetch_run_runtime(&self, run_id: &str) -> Result<Option<RunRuntimeRecord>> {
        self.init_db()?;
        let conn = self.open()?;
        conn.query_row(
            "SELECT run_id, pid, log_path, started_at, updated_at, finished_at, exit_code
             FROM run_runtime WHERE run_id = ?1",
            params![run_id],
            |row| {
                let started_raw: String = row.get(3)?;
                let updated_raw: String = row.get(4)?;
                let finished_raw: Option<String> = row.get(5)?;
                Ok(RunRuntimeRecord {
                    run_id: row.get(0)?,
                    pid: row.get::<_, Option<i64>>(1)?.map(|v| v as u32),
                    log_path: row.get::<_, Option<String>>(2)?.map(PathBuf::from),
                    started_at: parse_timestamp(&started_raw),
                    updated_at: parse_timestamp(&updated_raw),
                    finished_at: finished_raw.as_deref().map(parse_timestamp),
                    exit_code: row.get(6)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn finish_run_runtime(&self, run_id: &str, exit_code: i32) -> Result<()> {
        self.init_db()?;
        let conn = self.open()?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE run_runtime SET finished_at = ?1, updated_at = ?2, exit_code = ?3 WHERE run_id = ?4",
            params![now, now, exit_code, run_id],
        )?;
        Ok(())
    }

    pub fn insert_urls(&self, records: &[UrlRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut conn = self.open()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO urls (run_id, url, title, source_query, status, html_path, markdown_path, error, fetched_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
            )?;
            for record in records {
                stmt.execute(params![
                    record.run_id,
                    record.url,
                    record.title,
                    record.source_query,
                    record.status.as_str(),
                    record
                        .html_path
                        .as_ref()
                        .map(|p| p.to_string_lossy().to_string()),
                    record
                        .markdown_path
                        .as_ref()
                        .map(|p| p.to_string_lossy().to_string()),
                    record.error,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_url_fetched(
        &self,
        run_id: &str,
        url: &str,
        html_path: Option<&Path>,
        markdown_path: &Path,
    ) -> Result<()> {
        let conn = self.open()?;
        conn.execute(
            "UPDATE urls SET status = ?1, html_path = ?2, markdown_path = ?3, fetched_at = ?4
             WHERE run_id = ?5 AND url = ?6",
            params![
                UrlStatus::Fetched.as_str(),
                html_path.map(|p| p.to_string_lossy().to_string()),
                markdown_path.to_string_lossy().as_ref(),
                Utc::now().to_rfc3339(),
                run_id,
                url,
            ],
        )?;
        Ok(())
    }

    pub fn mark_url_failed(&self, run_id: &str, url: &str, error: &str) -> Result<()> {
        let conn = self.open()?;
        conn.execute(
            "UPDATE urls SET status = ?1, error = ?2, fetched_at = ?3
             WHERE run_id = ?4 AND url = ?5",
            params![
                UrlStatus::Failed.as_str(),
                error,
                Utc::now().to_rfc3339(),
                run_id,
                url,
            ],
        )?;
        Ok(())
    }

    pub fn fetch_run_stats(&self, run_id: &str) -> Result<(usize, usize, usize)> {
        let conn = self.open()?;
        let (total, fetched, failed): (i64, i64, i64) = conn.query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN status = ?2 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = ?3 THEN 1 ELSE 0 END), 0)
             FROM urls
             WHERE run_id = ?1",
            params![
                run_id,
                UrlStatus::Fetched.as_str(),
                UrlStatus::Failed.as_str()
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok((total as usize, fetched as usize, failed as usize))
    }

    pub fn list_run_urls(&self, run_id: &str, status: Option<UrlStatus>) -> Result<Vec<UrlRecord>> {
        let conn = self.open()?;
        let mut out = Vec::new();
        if let Some(st) = status {
            let mut stmt = conn.prepare(
                "SELECT run_id, url, title, source_query, status, html_path, markdown_path, error
                 FROM urls WHERE run_id = ?1 AND status = ?2 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![run_id, st.as_str()], map_url_row)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT run_id, url, title, source_query, status, html_path, markdown_path, error
                 FROM urls WHERE run_id = ?1 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![run_id], map_url_row)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }
}

// These take the connection, so that admission can run all three in one transaction.

fn create_run_on(conn: &Connection, run: &RunRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO runs (run_id, prompt, created_at, status, max_urls, max_agents, headful, output_dir)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            run.run_id,
            run.prompt,
            run.created_at.to_rfc3339(),
            run.status.as_str(),
            run.max_urls as i64,
            run.max_agents as i64,
            if run.headful { 1i64 } else { 0i64 },
            run.output_dir.to_string_lossy().as_ref(),
        ],
    )?;
    Ok(())
}

fn set_current_run_id_on(conn: &Connection, run_id: &str, scope: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO current_run (scope, run_id, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(scope) DO UPDATE SET
             run_id = excluded.run_id,
             updated_at = excluded.updated_at",
        params![scope, run_id, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

fn upsert_run_runtime_on(conn: &Connection, runtime: &RunRuntimeRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO run_runtime (run_id, pid, log_path, started_at, updated_at, finished_at, exit_code)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(run_id) DO UPDATE SET
             pid = excluded.pid,
             log_path = excluded.log_path,
             started_at = excluded.started_at,
             updated_at = excluded.updated_at,
             finished_at = COALESCE(run_runtime.finished_at, excluded.finished_at),
             exit_code = COALESCE(run_runtime.exit_code, excluded.exit_code)",
        params![
            runtime.run_id,
            runtime.pid.map(|p| p as i64),
            runtime.log_path.as_ref().map(|p| p.to_string_lossy().to_string()),
            runtime.started_at.to_rfc3339(),
            runtime.updated_at.to_rfc3339(),
            runtime.finished_at.map(|t| t.to_rfc3339()),
            runtime.exit_code,
        ],
    )?;
    Ok(())
}

fn map_run_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRecord> {
    let created_raw: String = row.get(2)?;
    let status_raw: String = row.get(3)?;
    let headful_int: i64 = row.get(6)?;
    let output_raw: String = row.get(7)?;
    Ok(RunRecord {
        run_id: row.get(0)?,
        prompt: row.get(1)?,
        created_at: parse_timestamp(&created_raw),
        status: RunStatus::parse(&status_raw),
        max_urls: row.get::<_, i64>(4)?.max(0) as usize,
        max_agents: row.get::<_, i64>(5)?.max(0) as usize,
        headful: headful_int != 0,
        output_dir: PathBuf::from(output_raw),
    })
}

fn map_url_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<UrlRecord> {
    let status_raw: String = row.get(4)?;
    Ok(UrlRecord {
        run_id: row.get(0)?,
        url: row.get(1)?,
        title: row.get(2)?,
        source_query: row.get(3)?,
        status: UrlStatus::parse(&status_raw),
        html_path: row.get::<_, Option<String>>(5)?.map(PathBuf::from),
        markdown_path: row.get::<_, Option<String>>(6)?.map(PathBuf::from),
        error: row.get(7)?,
    })
}

fn parse_timestamp(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
                .map(|ndt| ndt.and_utc())
        })
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S%.f")
                .map(|ndt| ndt.and_utc())
        })
        .unwrap_or(DateTime::UNIX_EPOCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_admission_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().join("t.db"));
        let now = Utc::now();
        let admit = |run_id: &str| {
            let run = RunRecord {
                run_id: run_id.into(),
                prompt: "p".into(),
                created_at: now,
                status: RunStatus::InProgress,
                max_urls: 1,
                max_agents: 1,
                headful: false,
                output_dir: "out".into(),
            };
            let runtime = RunRuntimeRecord {
                run_id: run_id.into(),
                pid: None,
                log_path: None,
                started_at: now,
                updated_at: now,
                finished_at: None,
                exit_code: None,
            };
            storage.admit_start_run(&run, &runtime, "default", |_| false)
        };
        admit("first").unwrap();
        let conn = storage.open().unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_last_write BEFORE INSERT ON run_runtime
             BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        )
        .unwrap();
        assert!(admit("second").is_err());
        assert!(storage.fetch_run("second").unwrap().is_none());
        assert_eq!(
            storage.fetch_current_run_id("default").unwrap().as_deref(),
            Some("first")
        );
    }

    #[test]
    fn roundtrip_run_urls_and_runtime() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = Storage::new(tmp.path().join("test.db"));
        storage.init_db().unwrap();

        let now = Utc::now();
        let run = RunRecord {
            run_id: "run-1".into(),
            prompt: "quiet dishwasher".into(),
            created_at: now,
            status: RunStatus::InProgress,
            max_urls: 50,
            max_agents: 8,
            headful: true,
            output_dir: tmp.path().join("run-1"),
        };
        storage.create_run(&run).unwrap();
        storage.set_current_run_id("run-1", "default").unwrap();
        assert_eq!(
            storage.fetch_current_run_id("default").unwrap().as_deref(),
            Some("run-1")
        );

        storage
            .insert_urls(&[UrlRecord {
                run_id: "run-1".into(),
                url: "https://example.com/a".into(),
                title: Some("Example A".into()),
                source_query: "Lane: query".into(),
                status: UrlStatus::Pending,
                html_path: None,
                markdown_path: None,
                error: None,
            }])
            .unwrap();

        storage
            .mark_url_fetched(
                "run-1",
                "https://example.com/a",
                None,
                Path::new("/tmp/a.md"),
            )
            .unwrap();
        assert_eq!(storage.fetch_run_stats("run-1").unwrap(), (1, 1, 0));

        // Verify empty, mixed pending/fetched/failed counts under the single aggregate query.
        assert_eq!(storage.fetch_run_stats("missing-run").unwrap(), (0, 0, 0));
        storage
            .insert_urls(&[
                UrlRecord {
                    run_id: "run-1".into(),
                    url: "https://example.com/b".into(),
                    title: None,
                    source_query: "Lane: q".into(),
                    status: UrlStatus::Pending,
                    html_path: None,
                    markdown_path: None,
                    error: None,
                },
                UrlRecord {
                    run_id: "run-1".into(),
                    url: "https://example.com/c".into(),
                    title: None,
                    source_query: "Lane: q".into(),
                    status: UrlStatus::Pending,
                    html_path: None,
                    markdown_path: None,
                    error: None,
                },
            ])
            .unwrap();
        storage
            .mark_url_failed("run-1", "https://example.com/c", "403")
            .unwrap();
        assert_eq!(storage.fetch_run_stats("run-1").unwrap(), (3, 1, 1));

        storage
            .update_run_status("run-1", RunStatus::Completed)
            .unwrap();
        let fetched = storage.fetch_run("run-1").unwrap().unwrap();
        assert_eq!(fetched.status, RunStatus::Completed);
    }
}
