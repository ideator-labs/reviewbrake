//! SQLite WAL ledger for RoundRecord rows, hunk observations, and loop metadata.

use crate::model::{Finding, HunkObservation, RoundRecord};
use rusqlite::{params, Connection, OptionalExtension};

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &str) -> Result<Store, String> {
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if !mode.eq_ignore_ascii_case("wal") && path != ":memory:" {
            return Err(format!("could not enable WAL mode, got {mode}"));
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS rounds (
                round_id INTEGER PRIMARY KEY,
                commit_sha TEXT NOT NULL,
                ci_passed INTEGER NOT NULL,
                prod_loc_added INTEGER NOT NULL,
                test_loc_added INTEGER NOT NULL,
                touched_hunks TEXT NOT NULL,
                in_scope_findings TEXT NOT NULL,
                quarantined_findings TEXT NOT NULL,
                severity_score INTEGER NOT NULL,
                verdict TEXT NOT NULL,
                trip_reasons TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS hunk_obs (
                round_id INTEGER NOT NULL,
                file TEXT NOT NULL,
                hunk_key TEXT NOT NULL,
                content_hash TEXT NOT NULL,
                PRIMARY KEY (round_id, hunk_key)
            );
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )
        .map_err(|e| e.to_string())?;
        Ok(Store { conn })
    }

    pub fn journal_mode(&self) -> Result<String, String> {
        self.conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .map_err(|e| e.to_string())
    }

    pub fn next_round_id(&self) -> Result<i64, String> {
        self.conn
            .query_row("SELECT COALESCE(MAX(round_id), 0) + 1 FROM rounds", [], |r| r.get(0))
            .map_err(|e| e.to_string())
    }

    /// Insert the round and its hunk observations atomically.
    pub fn insert_round(&mut self, r: &RoundRecord, hunks: &[(String, String, String)]) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO rounds VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                r.round_id,
                r.commit_sha,
                r.ci_passed as i64,
                r.prod_loc_added,
                r.test_loc_added,
                serde_json::to_string(&r.touched_hunks).unwrap(),
                serde_json::to_string(&r.in_scope_findings).unwrap(),
                serde_json::to_string(&r.quarantined_findings).unwrap(),
                r.severity_score,
                r.verdict,
                serde_json::to_string(&r.trip_reasons).unwrap(),
            ],
        )
        .map_err(|e| e.to_string())?;
        for (file, key, hash) in hunks {
            tx.execute(
                "INSERT OR REPLACE INTO hunk_obs VALUES (?1, ?2, ?3, ?4)",
                params![r.round_id, file, key, hash],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())
    }

    pub fn rounds(&self) -> Result<Vec<RoundRecord>, String> {
        let mut st = self
            .conn
            .prepare("SELECT round_id, commit_sha, ci_passed, prod_loc_added, test_loc_added, touched_hunks, in_scope_findings, quarantined_findings, severity_score, verdict, trip_reasons FROM rounds ORDER BY round_id")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], |row| {
                let parse = |s: String| serde_json::from_str::<Vec<String>>(&s).unwrap_or_default();
                let parse_f = |s: String| serde_json::from_str::<Vec<Finding>>(&s).unwrap_or_default();
                Ok(RoundRecord {
                    round_id: row.get(0)?,
                    commit_sha: row.get(1)?,
                    ci_passed: row.get::<_, i64>(2)? != 0,
                    prod_loc_added: row.get(3)?,
                    test_loc_added: row.get(4)?,
                    touched_hunks: parse(row.get(5)?),
                    in_scope_findings: parse_f(row.get(6)?),
                    quarantined_findings: parse_f(row.get(7)?),
                    severity_score: row.get(8)?,
                    verdict: row.get(9)?,
                    trip_reasons: parse(row.get(10)?),
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    /// All observations for every hunk key, ordered by round.
    pub fn hunk_histories(&self) -> Result<Vec<(String, String, Vec<HunkObservation>)>, String> {
        let mut st = self
            .conn
            .prepare("SELECT file, hunk_key, round_id, content_hash FROM hunk_obs ORDER BY hunk_key, round_id")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    HunkObservation { round_id: r.get(2)?, content_hash: r.get(3)? },
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut out: Vec<(String, String, Vec<HunkObservation>)> = vec![];
        for row in rows {
            let (file, key, obs) = row.map_err(|e| e.to_string())?;
            match out.last_mut() {
                Some((_, k, v)) if *k == key => v.push(obs),
                _ => out.push((file, key, vec![obs])),
            }
        }
        Ok(out)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO meta VALUES (?1, ?2)",
                params![key, value],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>, String> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0))
            .optional()
            .map_err(|e| e.to_string())
    }
}
