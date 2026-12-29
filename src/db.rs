use rusqlite::{params, Connection};
use std::sync::Mutex;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct DailyRow {
    pub date: String,
    pub up: u64,
    pub down: u64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct PeriodRow {
    pub label: String,
    pub up: u64,
    pub down: u64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct AppRow {
    pub name: String,
    pub up: u64,
    pub down: u64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct HourRow {
    pub hour: i64,
    pub up: u64,
    pub down: u64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
pub struct Lifetime {
    pub up: u64,
    pub down: u64,
    pub samples: u64,
    pub app_samples: u64,
    pub first: String,
    pub last: String,
}

pub struct TrafficDB {
    conn: Mutex<Connection>,
}

impl TrafficDB {
    pub fn open(path: &std::path::Path) -> anyhow_lite::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS sys_samples (
                 ts   INTEGER PRIMARY KEY,
                 up   INTEGER NOT NULL,
                 down INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS app_samples (
                 ts   INTEGER NOT NULL,
                 pid  INTEGER NOT NULL,
                 name TEXT    NOT NULL,
                 up   INTEGER NOT NULL,
                 down INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_app_ts   ON app_samples(ts);
             CREATE INDEX IF NOT EXISTS idx_app_name ON app_samples(name, ts);",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn close(&self) {
        if let Ok(c) = self.conn.lock() {
            let _ = c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }

    pub fn save(&self, ts: f64, sys_up: u64, sys_down: u64, app_deltas: &[(u32, String, u64, u64)]) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|_| "db lock".to_string())?;
        conn.execute(
            "INSERT OR IGNORE INTO sys_samples(ts, up, down) VALUES(?,?,?)",
            params![ts as i64, sys_up as i64, sys_down as i64],
        )
        .map_err(|e| e.to_string())?;
        {
            let mut stmt = conn
                .prepare_cached("INSERT INTO app_samples(ts,pid,name,up,down) VALUES(?,?,?,?,?)")
                .map_err(|e| e.to_string())?;
            for (pid, name, u, d) in app_deltas {
                if *u != 0 || *d != 0 {
                    let _ = stmt.execute(params![ts as i64, *pid as i64, name, *u as i64, *d as i64]);
                }
            }
        }
        Ok(())
    }

    pub fn period_totals(&self, by: &str, limit: i64) -> Result<Vec<PeriodRow>, String> {
        let expr = match by {
            "day" => "date(ts,'unixepoch','localtime')",
            "month" => "strftime('%Y-%m',ts,'unixepoch','localtime')",
            "year" => "strftime('%Y',ts,'unixepoch','localtime')",
            _ => return Err("unknown period".into()),
        };
        let limit = limit.clamp(1, 2000);
        let conn = self.conn.lock().map_err(|_| "db lock".to_string())?;
        let sql = format!(
            "SELECT {} AS label, SUM(up), SUM(down) FROM sys_samples GROUP BY label ORDER BY label DESC LIMIT ?",
            expr
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![limit], |r| {
                Ok(PeriodRow {
                    label: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    up: r.get::<_, Option<i64>>(1)?.unwrap_or(0).max(0) as u64,
                    down: r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as u64,
                })
            })
            .map_err(|e| e.to_string())?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    pub fn lifetime_totals(&self) -> Lifetime {
        let Ok(conn) = self.conn.lock() else {
            return Lifetime::default();
        };
        let mut out = Lifetime::default();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT COALESCE(SUM(up),0), COALESCE(SUM(down),0), COUNT(*),
                    COALESCE(date(MIN(ts),'unixepoch','localtime'),''),
                    COALESCE(date(MAX(ts),'unixepoch','localtime'),'')
             FROM sys_samples",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                if let Ok(Some(r)) = rows.next() {
                    out.up = r.get::<_, i64>(0).unwrap_or(0).max(0) as u64;
                    out.down = r.get::<_, i64>(1).unwrap_or(0).max(0) as u64;
                    out.samples = r.get::<_, i64>(2).unwrap_or(0).max(0) as u64;
                    out.first = r.get::<_, String>(3).unwrap_or_default();
                    out.last = r.get::<_, String>(4).unwrap_or_default();
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare("SELECT COUNT(*) FROM app_samples") {
            if let Ok(mut rows) = stmt.query([]) {
                if let Ok(Some(r)) = rows.next() {
                    out.app_samples = r.get::<_, i64>(0).unwrap_or(0).max(0) as u64;
                }
            }
        }
        out
    }

    pub fn clear_all(&self) -> (u64, u64) {
        let Ok(conn) = self.conn.lock() else {
            return (0, 0);
        };
        let sys_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sys_samples", [], |r| r.get(0))
            .unwrap_or(0);
        let app_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM app_samples", [], |r| r.get(0))
            .unwrap_or(0);
        let _ = conn.execute_batch("DELETE FROM sys_samples; DELETE FROM app_samples; VACUUM;");
        (sys_rows.max(0) as u64, app_rows.max(0) as u64)
    }

    pub fn daily_totals(&self, days: i64) -> Vec<DailyRow> {
        let since = crate::util::now_ts() - days.max(1) * 86400;
        let Ok(conn) = self.conn.lock() else {
            return vec![];
        };
        let mut out = vec![];
        if let Ok(mut stmt) = conn.prepare(
            "SELECT date(ts,'unixepoch','localtime') AS d, SUM(up), SUM(down)
             FROM sys_samples WHERE ts >= ? GROUP BY d ORDER BY d",
        ) {
            if let Ok(rows) = stmt.query_map(params![since], |r| {
                Ok(DailyRow {
                    date: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    up: r.get::<_, Option<i64>>(1)?.unwrap_or(0).max(0) as u64,
                    down: r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as u64,
                })
            }) {
                out = rows.filter_map(|r| r.ok()).collect();
            }
        }
        out
    }

    pub fn today_totals(&self) -> (u64, u64) {
        let today = crate::util::local_date();
        let Ok(conn) = self.conn.lock() else {
            return (0, 0);
        };
        let row: Result<(i64, i64), _> = conn.query_row(
            "SELECT COALESCE(SUM(up),0), COALESCE(SUM(down),0)
             FROM sys_samples WHERE date(ts,'unixepoch','localtime') = ?",
            params![today],
            |r| Ok((r.get(0)?, r.get(1)?)),
        );
        match row {
            Ok((u, d)) => (u.max(0) as u64, d.max(0) as u64),
            Err(_) => (0, 0),
        }
    }

    pub fn hourly_totals(&self) -> Vec<HourRow> {
        let today = crate::util::local_date();
        let mut result: Vec<HourRow> = (0..24)
            .map(|h| HourRow {
                hour: h,
                up: 0,
                down: 0,
            })
            .collect();
        let Ok(conn) = self.conn.lock() else {
            return result;
        };
        if let Ok(mut stmt) = conn.prepare(
            "SELECT CAST(strftime('%H', ts,'unixepoch','localtime') AS INTEGER) AS h,
                    SUM(up), SUM(down)
             FROM sys_samples WHERE date(ts,'unixepoch','localtime') = ?
             GROUP BY h ORDER BY h",
        ) {
            if let Ok(rows) = stmt.query_map(params![today], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?.unwrap_or(0).max(0) as u64,
                    r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as u64,
                ))
            }) {
                for (h, u, d) in rows.filter_map(|r| r.ok()) {
                    if (0..24).contains(&h) {
                        result[h as usize] = HourRow { hour: h, up: u, down: d };
                    }
                }
            }
        }
        result
    }

    pub fn app_totals(&self, days: i64, limit: i64) -> Vec<AppRow> {
        let since = crate::util::now_ts() - days.max(1) * 86400;
        let Ok(conn) = self.conn.lock() else {
            return vec![];
        };
        let mut out = vec![];
        if let Ok(mut stmt) = conn.prepare(
            "SELECT name, SUM(up), SUM(down) FROM app_samples
             WHERE ts >= ? GROUP BY name
             ORDER BY (SUM(up)+SUM(down)) DESC LIMIT ?",
        ) {
            if let Ok(rows) = stmt.query_map(params![since, limit], |r| {
                Ok(AppRow {
                    name: r.get::<_, String>(0).unwrap_or_default(),
                    up: r.get::<_, Option<i64>>(1)?.unwrap_or(0).max(0) as u64,
                    down: r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as u64,
                })
            }) {
                out = rows.filter_map(|r| r.ok()).collect();
            }
        }
        out
    }

    pub fn app_totals_for_day(&self, day: &str, limit: i64) -> Vec<AppRow> {
        let Ok(conn) = self.conn.lock() else {
            return vec![];
        };
        let mut out = vec![];
        if let Ok(mut stmt) = conn.prepare(
            "SELECT name, SUM(up), SUM(down) FROM app_samples
             WHERE date(ts,'unixepoch','localtime') = ?
             GROUP BY name ORDER BY (SUM(up)+SUM(down)) DESC LIMIT ?",
        ) {
            if let Ok(rows) = stmt.query_map(params![day, limit], |r| {
                Ok(AppRow {
                    name: r.get::<_, String>(0).unwrap_or_default(),
                    up: r.get::<_, Option<i64>>(1)?.unwrap_or(0).max(0) as u64,
                    down: r.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as u64,
                })
            }) {
                out = rows.filter_map(|r| r.ok()).collect();
            }
        }
        out
    }
}

pub mod anyhow_lite {
    pub type Result<T> = std::result::Result<T, String>;
}