//! SQLite persistence for Flit.
//!
//! One connection is intended to be owned by a single blocking thread in the app. Methods are
//! synchronous and fast; callers on async runtimes should use `spawn_blocking` or a dedicated
//! store thread.

use std::path::Path;
use std::str::FromStr;

use chrono::{NaiveDate, NaiveTime};
use flit_core::{
    now_unix, AfterFinish, ConflictResolution, DownloadKind, DownloadRecord, DownloadStatus,
    HttpResume, PendingMove, ProbeInfo, QueueRecord, ScheduleRecord, ScheduleStart, SegmentState,
};
use rusqlite::{params, Connection, OptionalExtension};
use thiserror::Error;
use uuid::Uuid;

const SCHEMA_VERSION: i64 = 3;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("data encoding error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid data: {0}")]
    InvalidData(String),
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| StoreError::InvalidData(format!("cannot create data folder: {e}")))?;
        }
        let conn = Connection::open(path)?;
        let mut store = Self { conn };
        store.configure(true)?;
        store.migrate()?;
        store.ensure_default_queue()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        let mut store = Self { conn };
        store.configure(false)?;
        store.migrate()?;
        store.ensure_default_queue()?;
        Ok(store)
    }

    fn configure(&mut self, file_backed: bool) -> Result<(), StoreError> {
        self.conn
            .execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;
        if file_backed {
            // WAL allows safe readers while the single writer commits. Fall back silently if the
            // filesystem does not support WAL.
            let _ = self.conn.pragma_update(None, "journal_mode", "WAL");
            let _ = self.conn.pragma_update(None, "synchronous", "NORMAL");
        }
        Ok(())
    }

    fn migrate(&mut self) -> Result<(), StoreError> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::InvalidData(format!(
                "database schema version {version} is newer than this build supports ({SCHEMA_VERSION})"
            )));
        }
        if version == 0 {
            let tx = self.conn.transaction()?;
            tx.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS queues (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL UNIQUE,
                    max_concurrent INTEGER NOT NULL DEFAULT 4,
                    is_default INTEGER NOT NULL DEFAULT 0,
                    position INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS downloads (
                    id TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    url TEXT NOT NULL,
                    filename TEXT NOT NULL,
                    save_dir TEXT NOT NULL,
                    final_path TEXT,
                    queue_id INTEGER NOT NULL REFERENCES queues(id),
                    position INTEGER NOT NULL DEFAULT 0,
                    status TEXT NOT NULL,
                    auto_organize INTEGER NOT NULL DEFAULT 0,
                    conflict_resolution TEXT NOT NULL DEFAULT 'ask',
                    conflict_complete INTEGER NOT NULL DEFAULT 0,
                    size INTEGER,
                    downloaded INTEGER NOT NULL DEFAULT 0,
                    error TEXT,
                    resume_json TEXT,
                    torrent_info_hash TEXT,
                    torrent_selected_files_json TEXT,
                    connections INTEGER,
                    added_at INTEGER NOT NULL,
                    started_at INTEGER,
                    finished_at INTEGER
                );
                CREATE INDEX IF NOT EXISTS idx_downloads_queue ON downloads(queue_id, position);
                CREATE INDEX IF NOT EXISTS idx_downloads_status ON downloads(status);

                CREATE TABLE IF NOT EXISTS schedules (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    queue_id INTEGER NOT NULL REFERENCES queues(id) ON DELETE CASCADE,
                    enabled INTEGER NOT NULL DEFAULT 1,
                    start_kind TEXT NOT NULL,
                    start_date TEXT,
                    start_time TEXT NOT NULL,
                    days_mask INTEGER,
                    stop_time TEXT,
                    retries INTEGER,
                    after_finish TEXT NOT NULL DEFAULT 'none',
                    created_at INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_schedules_queue ON schedules(queue_id);

                CREATE TABLE IF NOT EXISTS pending_moves (
                    download_id TEXT PRIMARY KEY,
                    old_dir TEXT NOT NULL,
                    new_dir TEXT NOT NULL,
                    filename TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                );
                "#,
            )?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        if version > 0 && version < SCHEMA_VERSION {
            let tx = self.conn.transaction()?;
            if version < 2 {
                tx.execute(
                    "ALTER TABLE downloads ADD COLUMN auto_organize INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
            }
            if version < 3 {
                tx.execute(
                    "ALTER TABLE downloads ADD COLUMN conflict_resolution TEXT NOT NULL DEFAULT 'ask'",
                    [],
                )?;
                tx.execute(
                    "ALTER TABLE downloads ADD COLUMN conflict_complete INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
                tx.execute_batch(
                    "CREATE TABLE IF NOT EXISTS pending_moves (
                        download_id TEXT PRIMARY KEY,
                        old_dir TEXT NOT NULL,
                        new_dir TEXT NOT NULL,
                        filename TEXT NOT NULL,
                        created_at INTEGER NOT NULL
                    );",
                )?;
            }
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        Ok(())
    }

    fn ensure_default_queue(&mut self) -> Result<QueueRecord, StoreError> {
        if let Some(queue) = self
            .conn
            .query_row(
                "SELECT id, name, max_concurrent, is_default, position FROM queues WHERE is_default = 1 ORDER BY id LIMIT 1",
                [],
                map_queue,
            )
            .optional()?
        {
            return Ok(queue);
        }
        let now = now_unix();
        self.conn.execute(
            "INSERT INTO queues(name, max_concurrent, is_default, position, created_at) VALUES ('Main Downloads', 4, 1, 0, ?1)",
            params![now],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(QueueRecord {
            id,
            name: "Main Downloads".to_string(),
            max_concurrent: 4,
            is_default: true,
            position: 0,
        })
    }

    pub fn default_queue(&self) -> Result<QueueRecord, StoreError> {
        self.conn
            .query_row(
                "SELECT id, name, max_concurrent, is_default, position FROM queues WHERE is_default = 1 ORDER BY id LIMIT 1",
                [],
                map_queue,
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound("default queue".into()))
    }

    pub fn list_queues(&self) -> Result<Vec<QueueRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, max_concurrent, is_default, position FROM queues ORDER BY position ASC, id ASC",
        )?;
        let rows = stmt.query_map([], map_queue)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_queue(&self, id: i64) -> Result<Option<QueueRecord>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, name, max_concurrent, is_default, position FROM queues WHERE id = ?1",
                params![id],
                map_queue,
            )
            .optional()?)
    }

    pub fn create_queue(
        &mut self,
        name: &str,
        max_concurrent: u32,
    ) -> Result<QueueRecord, StoreError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(StoreError::InvalidData("queue name cannot be empty".into()));
        }
        if name.eq_ignore_ascii_case("Main Downloads") {
            return Err(StoreError::InvalidData(
                "that queue name is reserved for the default queue".into(),
            ));
        }
        let position: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position), 0) + 1 FROM queues",
            [],
            |row| row.get(0),
        )?;
        let now = now_unix();
        self.conn.execute(
            "INSERT INTO queues(name, max_concurrent, is_default, position, created_at) VALUES (?1, ?2, 0, ?3, ?4)",
            params![name, max_concurrent.max(1) as i64, position, now],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(QueueRecord {
            id,
            name: name.to_string(),
            max_concurrent: max_concurrent.max(1),
            is_default: false,
            position,
        })
    }

    pub fn update_queue(&self, queue: &QueueRecord) -> Result<(), StoreError> {
        let name = queue.name.trim();
        if name.is_empty() {
            return Err(StoreError::InvalidData("queue name cannot be empty".into()));
        }
        let changed = self.conn.execute(
            "UPDATE queues SET name = ?1, max_concurrent = ?2 WHERE id = ?3",
            params![name, queue.max_concurrent.max(1) as i64, queue.id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("queue {}", queue.id)));
        }
        Ok(())
    }

    /// Deletes a non-default queue. Its downloads move to the default queue, and its schedules
    /// are removed by the foreign-key cascade.
    pub fn delete_queue(&mut self, id: i64) -> Result<(), StoreError> {
        let queue = self
            .get_queue(id)?
            .ok_or_else(|| StoreError::NotFound(format!("queue {id}")))?;
        if queue.is_default {
            return Err(StoreError::InvalidData(
                "the default queue cannot be deleted".into(),
            ));
        }
        let default_id = self.default_queue()?.id;
        let next_pos: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position), 0) + 1 FROM downloads WHERE queue_id = ?1",
            params![default_id],
            |row| row.get(0),
        )?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE downloads SET queue_id = ?1, position = position + ?2 WHERE queue_id = ?3",
            params![default_id, next_pos - 1, id],
        )?;
        tx.execute("DELETE FROM queues WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn next_download_position(&self, queue_id: i64) -> Result<i64, StoreError> {
        let pos: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position), 0) + 1 FROM downloads WHERE queue_id = ?1",
            params![queue_id],
            |row| row.get(0),
        )?;
        Ok(pos)
    }

    pub fn insert_download(&self, d: &DownloadRecord) -> Result<(), StoreError> {
        self.conn.execute(
            r#"INSERT INTO downloads(
                id, kind, url, filename, save_dir, final_path, queue_id, position, status,
                auto_organize, conflict_resolution, conflict_complete, size, downloaded, error,
                resume_json, torrent_info_hash, torrent_selected_files_json, connections,
                added_at, started_at, finished_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)"#,
            params![
                d.id.to_string(),
                d.kind.as_str(),
                d.url,
                d.filename,
                d.save_dir,
                d.final_path,
                d.queue_id,
                d.position,
                d.status.as_str(),
                d.auto_organize as i64,
                d.conflict_resolution.as_str(),
                d.conflict_complete as i64,
                opt_u64_to_i64(d.size),
                u64_to_i64(d.downloaded),
                d.error,
                resume_to_json(d.resume.as_ref())?,
                d.torrent_info_hash,
                opt_usize_vec_to_json(d.torrent_selected_files.as_deref())?,
                d.connections.map(|c| c as i64),
                d.added_at,
                d.started_at,
                d.finished_at,
            ],
        )?;
        Ok(())
    }

    pub fn update_download(&self, d: &DownloadRecord) -> Result<(), StoreError> {
        let changed = self.conn.execute(
            r#"UPDATE downloads SET
                kind = ?2, url = ?3, filename = ?4, save_dir = ?5, final_path = ?6,
                queue_id = ?7, position = ?8, status = ?9, auto_organize = ?10,
                conflict_resolution = ?11, conflict_complete = ?12, size = ?13,
                downloaded = ?14, error = ?15, resume_json = ?16, torrent_info_hash = ?17,
                torrent_selected_files_json = ?18, connections = ?19, added_at = ?20,
                started_at = ?21, finished_at = ?22
               WHERE id = ?1"#,
            params![
                d.id.to_string(),
                d.kind.as_str(),
                d.url,
                d.filename,
                d.save_dir,
                d.final_path,
                d.queue_id,
                d.position,
                d.status.as_str(),
                d.auto_organize as i64,
                d.conflict_resolution.as_str(),
                d.conflict_complete as i64,
                opt_u64_to_i64(d.size),
                u64_to_i64(d.downloaded),
                d.error,
                resume_to_json(d.resume.as_ref())?,
                d.torrent_info_hash,
                opt_usize_vec_to_json(d.torrent_selected_files.as_deref())?,
                d.connections.map(|c| c as i64),
                d.added_at,
                d.started_at,
                d.finished_at,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("download {}", d.id)));
        }
        Ok(())
    }

    pub fn record_pending_move(&self, m: &PendingMove) -> Result<(), StoreError> {
        self.conn.execute(
            r#"INSERT INTO pending_moves(download_id, old_dir, new_dir, filename, created_at)
               VALUES (?1, ?2, ?3, ?4, ?5)
               ON CONFLICT(download_id) DO UPDATE SET
                 old_dir = excluded.old_dir, new_dir = excluded.new_dir,
                 filename = excluded.filename, created_at = excluded.created_at"#,
            params![
                m.download_id.to_string(),
                m.old_dir,
                m.new_dir,
                m.filename,
                m.created_at
            ],
        )?;
        Ok(())
    }

    pub fn clear_pending_move(&self, id: Uuid) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM pending_moves WHERE download_id = ?1",
            params![id.to_string()],
        )?;
        Ok(())
    }

    pub fn list_pending_moves(&self) -> Result<Vec<PendingMove>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT download_id, old_dir, new_dir, filename, created_at FROM pending_moves ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let id_text: String = row.get(0)?;
            let id = Uuid::parse_str(&id_text).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            Ok(PendingMove {
                download_id: id,
                old_dir: row.get(1)?,
                new_dir: row.get(2)?,
                filename: row.get(3)?,
                created_at: row.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn delete_download(&self, id: Uuid) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM downloads WHERE id = ?1",
            params![id.to_string()],
        )?;
        Ok(())
    }

    pub fn get_download(&self, id: Uuid) -> Result<Option<DownloadRecord>, StoreError> {
        Ok(self
            .conn
            .query_row(
                &format!("{DOWNLOAD_SELECT} WHERE id = ?1"),
                params![id.to_string()],
                map_download,
            )
            .optional()?)
    }

    pub fn list_downloads(&self) -> Result<Vec<DownloadRecord>, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "{DOWNLOAD_SELECT} ORDER BY queue_id ASC, position ASC, added_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], map_download)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn insert_schedule(&mut self, s: &ScheduleRecord) -> Result<i64, StoreError> {
        let (kind, date, time, days) = encode_start(&s.start)?;
        let now = now_unix();
        self.conn.execute(
            r#"INSERT INTO schedules(queue_id, enabled, start_kind, start_date, start_time, days_mask,
                                     stop_time, retries, after_finish, created_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"#,
            params![
                s.queue_id,
                s.enabled as i64,
                kind,
                date,
                time,
                days,
                s.stop_time.map(|t| t.format("%H:%M:%S").to_string()),
                s.retries.map(|r| r as i64),
                s.after_finish.as_str(),
                now,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn update_schedule(&self, s: &ScheduleRecord) -> Result<(), StoreError> {
        let (kind, date, time, days) = encode_start(&s.start)?;
        let changed = self.conn.execute(
            r#"UPDATE schedules SET queue_id = ?2, enabled = ?3, start_kind = ?4, start_date = ?5,
                    start_time = ?6, days_mask = ?7, stop_time = ?8, retries = ?9, after_finish = ?10
               WHERE id = ?1"#,
            params![
                s.id,
                s.queue_id,
                s.enabled as i64,
                kind,
                date,
                time,
                days,
                s.stop_time.map(|t| t.format("%H:%M:%S").to_string()),
                s.retries.map(|r| r as i64),
                s.after_finish.as_str(),
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("schedule {}", s.id)));
        }
        Ok(())
    }

    pub fn delete_schedule(&self, id: i64) -> Result<(), StoreError> {
        self.conn
            .execute("DELETE FROM schedules WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn get_schedule(&self, id: i64) -> Result<Option<ScheduleRecord>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, queue_id, enabled, start_kind, start_date, start_time, days_mask, stop_time, retries, after_finish FROM schedules WHERE id = ?1",
                params![id],
                map_schedule,
            )
            .optional()?)
    }

    pub fn list_schedules(&self) -> Result<Vec<ScheduleRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, queue_id, enabled, start_kind, start_date, start_time, days_mask, stop_time, retries, after_finish FROM schedules ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], map_schedule)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

const DOWNLOAD_SELECT: &str = r#"SELECT id, kind, url, filename, save_dir, final_path, queue_id, position, status,
    auto_organize, conflict_resolution, conflict_complete, size, downloaded, error, resume_json,
    torrent_info_hash, torrent_selected_files_json, connections, added_at, started_at,
    finished_at FROM downloads"#;

fn map_queue(row: &rusqlite::Row<'_>) -> rusqlite::Result<QueueRecord> {
    Ok(QueueRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        max_concurrent: row.get::<_, i64>(2)?.max(1) as u32,
        is_default: row.get::<_, i64>(3)? != 0,
        position: row.get(4)?,
    })
}

fn u64_to_i64(value: u64) -> i64 {
    value.min(i64::MAX as u64) as i64
}

fn opt_u64_to_i64(value: Option<u64>) -> Option<i64> {
    value.map(u64_to_i64)
}

fn from_i64_u64(value: i64) -> u64 {
    value.max(0) as u64
}

fn resume_to_json(resume: Option<&HttpResume>) -> Result<Option<String>, StoreError> {
    match resume {
        Some(value) => Ok(Some(serde_json::to_string(value)?)),
        None => Ok(None),
    }
}

fn resume_from_json(value: Option<String>) -> rusqlite::Result<Option<HttpResume>> {
    match value {
        Some(text) => serde_json::from_str::<HttpResume>(&text)
            .map(Some)
            .map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            }),
        None => Ok(None),
    }
}

fn opt_usize_vec_to_json(value: Option<&[usize]>) -> Result<Option<String>, StoreError> {
    match value {
        Some(items) => Ok(Some(serde_json::to_string(items)?)),
        None => Ok(None),
    }
}

fn map_download(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadRecord> {
    let id_text: String = row.get(0)?;
    let id = Uuid::parse_str(&id_text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let kind_text: String = row.get(1)?;
    let kind = DownloadKind::from_str(&kind_text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        )
    })?;
    let status_text: String = row.get(8)?;
    let status = DownloadStatus::from_str(&status_text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            8,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        )
    })?;
    let conflict_text: String = row.get(10)?;
    let conflict_resolution = ConflictResolution::from_str(&conflict_text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            10,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        )
    })?;
    let selected_json: Option<String> = row.get(17)?;
    let torrent_selected_files = match selected_json {
        Some(text) => Some(serde_json::from_str::<Vec<usize>>(&text).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(17, rusqlite::types::Type::Text, Box::new(e))
        })?),
        None => None,
    };
    Ok(DownloadRecord {
        id,
        kind,
        url: row.get(2)?,
        filename: row.get(3)?,
        save_dir: row.get(4)?,
        final_path: row.get(5)?,
        queue_id: row.get(6)?,
        position: row.get(7)?,
        status,
        auto_organize: row.get::<_, i64>(9)? != 0,
        conflict_resolution,
        conflict_complete: row.get::<_, i64>(11)? != 0,
        size: row.get::<_, Option<i64>>(12)?.map(from_i64_u64),
        downloaded: from_i64_u64(row.get::<_, i64>(13)?),
        error: row.get(14)?,
        resume: resume_from_json(row.get(15)?)?,
        torrent_info_hash: row.get(16)?,
        torrent_selected_files,
        connections: row.get::<_, Option<i64>>(18)?.map(|c| c.max(1) as u32),
        added_at: row.get(19)?,
        started_at: row.get(20)?,
        finished_at: row.get(21)?,
    })
}

type EncodedStart = (&'static str, Option<String>, String, Option<i64>);

fn encode_start(start: &ScheduleStart) -> Result<EncodedStart, StoreError> {
    match start {
        ScheduleStart::Once { date, time } => Ok((
            "once",
            Some(date.format("%Y-%m-%d").to_string()),
            time.format("%H:%M:%S").to_string(),
            None,
        )),
        ScheduleStart::Weekly { days, time } => {
            let mut mask = 0i64;
            for (i, day) in days.iter().enumerate() {
                if *day {
                    mask |= 1 << i;
                }
            }
            Ok((
                "weekly",
                None,
                time.format("%H:%M:%S").to_string(),
                Some(mask),
            ))
        }
    }
}

fn parse_time(text: &str) -> rusqlite::Result<NaiveTime> {
    NaiveTime::parse_from_str(text, "%H:%M:%S").map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn map_schedule(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduleRecord> {
    let id: i64 = row.get(0)?;
    let queue_id: i64 = row.get(1)?;
    let enabled: bool = row.get::<_, i64>(2)? != 0;
    let kind: String = row.get(3)?;
    let date: Option<String> = row.get(4)?;
    let time_text: String = row.get(5)?;
    let days_mask: Option<i64> = row.get(6)?;
    let stop_text: Option<String> = row.get(7)?;
    let retries: Option<i64> = row.get(8)?;
    let after_text: String = row.get(9)?;

    let time = parse_time(&time_text)?;
    let start = match kind.as_str() {
        "once" => {
            let date_text = date.ok_or_else(|| {
                rusqlite::Error::InvalidColumnType(
                    4,
                    "start_date".into(),
                    rusqlite::types::Type::Null,
                )
            })?;
            let date = NaiveDate::parse_from_str(&date_text, "%Y-%m-%d").map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    4,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            ScheduleStart::Once { date, time }
        }
        "weekly" => {
            let mask = days_mask.unwrap_or(0);
            let mut days = [false; 7];
            for (i, day) in days.iter_mut().enumerate() {
                *day = (mask & (1 << i)) != 0;
            }
            ScheduleStart::Weekly { days, time }
        }
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unknown schedule kind: {other}"),
                )),
            ))
        }
    };
    let stop_time = match stop_text {
        Some(text) => Some(parse_time(&text)?),
        None => None,
    };
    let after_finish = AfterFinish::from_str(&after_text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            9,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        )
    })?;
    Ok(ScheduleRecord {
        id,
        queue_id,
        enabled,
        start,
        stop_time,
        retries: retries.map(|r| r.max(0) as u32),
        after_finish,
    })
}

/// Helper for tests: a minimal probe with no HTTP metadata.
pub fn test_probe(filename: &str, total: Option<u64>, resumable: bool) -> ProbeInfo {
    ProbeInfo {
        final_url: String::new(),
        filename: filename.to_string(),
        total_size: total,
        resumable,
        etag: None,
        last_modified: None,
        content_type: None,
    }
}

/// Helper for tests: a finished segment list covering `total`.
pub fn test_segments(total: u64, segments: &[SegmentState]) -> Vec<SegmentState> {
    let _ = total;
    segments.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDate, NaiveTime};
    use tempfile::tempdir;

    fn sample_download(queue_id: i64, id: Uuid) -> DownloadRecord {
        DownloadRecord {
            id,
            kind: DownloadKind::Http,
            url: "http://example.test/file.bin".into(),
            filename: "file.bin".into(),
            save_dir: "C:\\Downloads".into(),
            final_path: None,
            queue_id,
            position: 1,
            status: DownloadStatus::Queued,
            auto_organize: false,
            conflict_resolution: ConflictResolution::Ask,
            conflict_complete: false,
            size: None,
            downloaded: 0,
            error: None,
            resume: None,
            torrent_info_hash: None,
            torrent_selected_files: None,
            connections: Some(8),
            added_at: now_unix(),
            started_at: None,
            finished_at: None,
        }
    }

    #[test]
    fn default_queue_is_created_and_persists() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("flit.db");
        {
            let store = Store::open(&path).unwrap();
            let q = store.default_queue().unwrap();
            assert_eq!(q.name, "Main Downloads");
            assert!(q.is_default);
            assert_eq!(store.list_queues().unwrap().len(), 1);
        }
        {
            let store = Store::open(&path).unwrap();
            assert_eq!(store.list_queues().unwrap().len(), 1);
        }
    }

    #[test]
    fn download_roundtrip_with_resume_state() {
        let store = Store::open_in_memory().unwrap();
        let q = store.default_queue().unwrap();
        let id = Uuid::new_v4();
        let mut d = sample_download(q.id, id);
        d.resume = Some(HttpResume {
            probe: test_probe("file.bin", Some(1000), true),
            segments: vec![SegmentState::new(0, 600), SegmentState::new(600, 1000)],
        });
        d.torrent_selected_files = Some(vec![0, 2]);
        store.insert_download(&d).unwrap();
        let loaded = store.get_download(id).unwrap().unwrap();
        assert_eq!(loaded.id, id);
        assert_eq!(loaded.filename, "file.bin");
        assert_eq!(loaded.resume, d.resume);
        assert_eq!(loaded.torrent_selected_files, Some(vec![0, 2]));
        assert_eq!(loaded.connections, Some(8));

        let mut updated = loaded.clone();
        updated.status = DownloadStatus::Completed;
        updated.downloaded = 1000;
        updated.size = Some(1000);
        updated.final_path = Some("C:\\Downloads\\file.bin".into());
        store.update_download(&updated).unwrap();
        let loaded = store.get_download(id).unwrap().unwrap();
        assert_eq!(loaded.status, DownloadStatus::Completed);
        assert_eq!(loaded.downloaded, 1000);
        assert_eq!(loaded.size, Some(1000));
        assert_eq!(
            loaded.final_path.as_deref(),
            Some("C:\\Downloads\\file.bin")
        );

        store.delete_download(id).unwrap();
        assert!(store.get_download(id).unwrap().is_none());
    }

    #[test]
    fn queues_manage_downloads_and_schedules() {
        let mut store = Store::open_in_memory().unwrap();
        let default = store.default_queue().unwrap();
        let q = store.create_queue("Nightly", 2).unwrap();
        assert!(!q.is_default);
        assert_eq!(q.max_concurrent, 2);

        let d = sample_download(q.id, Uuid::new_v4());
        store.insert_download(&d).unwrap();
        let sched = ScheduleRecord {
            id: 0,
            queue_id: q.id,
            enabled: true,
            start: ScheduleStart::Once {
                date: NaiveDate::from_ymd_opt(2026, 12, 17).unwrap(),
                time: NaiveTime::from_hms_opt(2, 30, 0).unwrap(),
            },
            stop_time: None,
            retries: Some(3),
            after_finish: AfterFinish::None,
        };
        let sid = store.insert_schedule(&sched).unwrap();
        assert!(store.get_schedule(sid).unwrap().is_some());

        store
            .update_queue(&QueueRecord {
                name: "Night".into(),
                max_concurrent: 5,
                ..q.clone()
            })
            .unwrap();
        assert_eq!(store.get_queue(q.id).unwrap().unwrap().name, "Night");

        store.delete_queue(q.id).unwrap();
        assert!(store.get_queue(q.id).unwrap().is_none());
        let moved = store.get_download(d.id).unwrap().unwrap();
        assert_eq!(moved.queue_id, default.id);
        assert!(store.get_schedule(sid).unwrap().is_none());
    }

    #[test]
    fn cannot_delete_default_or_create_empty_queue() {
        let mut store = Store::open_in_memory().unwrap();
        let default = store.default_queue().unwrap();
        assert!(store.delete_queue(default.id).is_err());
        assert!(store.create_queue("   ", 2).is_err());
        assert!(store.create_queue("main downloads", 2).is_err());
    }

    #[test]
    fn weekly_schedule_roundtrip() {
        let mut store = Store::open_in_memory().unwrap();
        let q = store.default_queue().unwrap();
        let mut days = [false; 7];
        days[0] = true;
        days[2] = true;
        days[6] = true;
        let s = ScheduleRecord {
            id: 0,
            queue_id: q.id,
            enabled: false,
            start: ScheduleStart::Weekly {
                days,
                time: NaiveTime::from_hms_opt(23, 5, 9).unwrap(),
            },
            stop_time: Some(NaiveTime::from_hms_opt(6, 0, 0).unwrap()),
            retries: None,
            after_finish: AfterFinish::Sleep,
        };
        let id = store.insert_schedule(&s).unwrap();
        let loaded = store.get_schedule(id).unwrap().unwrap();
        assert_eq!(loaded.start, s.start);
        assert_eq!(loaded.stop_time, s.stop_time);
        assert!(!loaded.enabled);
        assert_eq!(loaded.after_finish, AfterFinish::Sleep);

        let mut changed = loaded.clone();
        changed.enabled = true;
        changed.after_finish = AfterFinish::Shutdown;
        changed.stop_time = None;
        store.update_schedule(&changed).unwrap();
        let loaded = store.get_schedule(id).unwrap().unwrap();
        assert!(loaded.enabled);
        assert_eq!(loaded.after_finish, AfterFinish::Shutdown);
        assert_eq!(loaded.stop_time, None);
        store.delete_schedule(id).unwrap();
        assert!(store.get_schedule(id).unwrap().is_none());
    }

    #[test]
    fn file_database_reopens_with_downloads() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("flit.db");
        let id = Uuid::new_v4();
        {
            let store = Store::open(&path).unwrap();
            let q = store.default_queue().unwrap();
            store.insert_download(&sample_download(q.id, id)).unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert!(store.get_download(id).unwrap().is_some());
        assert_eq!(store.list_downloads().unwrap().len(), 1);
    }

    #[test]
    fn conflict_resolution_and_pending_moves_roundtrip() {
        let store = Store::open_in_memory().unwrap();
        let q = store.default_queue().unwrap();
        let id = Uuid::new_v4();
        let mut d = sample_download(q.id, id);
        d.conflict_resolution = ConflictResolution::KeepBoth;
        d.conflict_complete = true;
        d.status = DownloadStatus::NeedsDecision;
        store.insert_download(&d).unwrap();
        let loaded = store.get_download(id).unwrap().unwrap();
        assert_eq!(loaded.conflict_resolution, ConflictResolution::KeepBoth);
        assert!(loaded.conflict_complete);
        assert_eq!(loaded.status, DownloadStatus::NeedsDecision);

        let pending = PendingMove {
            download_id: id,
            old_dir: "C:\\old".into(),
            new_dir: "C:\\new".into(),
            filename: "file.bin".into(),
            created_at: 123,
        };
        store.record_pending_move(&pending).unwrap();
        assert_eq!(store.list_pending_moves().unwrap(), vec![pending]);
        store.clear_pending_move(id).unwrap();
        assert!(store.list_pending_moves().unwrap().is_empty());
    }

    fn create_legacy_database(path: &Path, version: i64) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE queues (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                max_concurrent INTEGER NOT NULL DEFAULT 4,
                is_default INTEGER NOT NULL DEFAULT 0,
                position INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE downloads (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                url TEXT NOT NULL,
                filename TEXT NOT NULL,
                save_dir TEXT NOT NULL,
                final_path TEXT,
                queue_id INTEGER NOT NULL REFERENCES queues(id),
                position INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                size INTEGER,
                downloaded INTEGER NOT NULL DEFAULT 0,
                error TEXT,
                resume_json TEXT,
                torrent_info_hash TEXT,
                torrent_selected_files_json TEXT,
                connections INTEGER,
                added_at INTEGER NOT NULL,
                started_at INTEGER,
                finished_at INTEGER
            );
            CREATE TABLE schedules (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                queue_id INTEGER NOT NULL REFERENCES queues(id) ON DELETE CASCADE,
                enabled INTEGER NOT NULL DEFAULT 1,
                start_kind TEXT NOT NULL,
                start_date TEXT,
                start_time TEXT NOT NULL,
                days_mask INTEGER,
                stop_time TEXT,
                retries INTEGER,
                after_finish TEXT NOT NULL DEFAULT 'none',
                created_at INTEGER NOT NULL
            );
            INSERT INTO queues(name, max_concurrent, is_default, position, created_at)
                VALUES ('Main Downloads', 4, 1, 0, 1);
            INSERT INTO downloads(id, kind, url, filename, save_dir, queue_id, position, status, added_at)
                VALUES ('11111111-1111-1111-1111-111111111111', 'http', 'http://example.test/a',
                        'a.bin', 'C:\\Downloads', 1, 1, 'paused', 1);
            "#,
        )
        .unwrap();
        if version >= 2 {
            conn.execute(
                "ALTER TABLE downloads ADD COLUMN auto_organize INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", version).unwrap();
    }

    #[test]
    fn migrates_v1_database_preserving_download() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("legacy-v1.db");
        create_legacy_database(&path, 1);
        let store = Store::open(&path).unwrap();
        let id = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        let loaded = store.get_download(id).unwrap().unwrap();
        assert_eq!(loaded.filename, "a.bin");
        assert!(!loaded.auto_organize);
        assert_eq!(loaded.conflict_resolution, ConflictResolution::Ask);
        assert!(!loaded.conflict_complete);
        // New columns and the pending-move table are writable after migration.
        let mut changed = loaded;
        changed.conflict_resolution = ConflictResolution::Overwrite;
        store.update_download(&changed).unwrap();
        store
            .record_pending_move(&PendingMove {
                download_id: id,
                old_dir: "C:\\Downloads".into(),
                new_dir: "D:\\Downloads".into(),
                filename: "a.bin".into(),
                created_at: 2,
            })
            .unwrap();
        assert_eq!(store.list_pending_moves().unwrap().len(), 1);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.list_pending_moves().unwrap().len(), 1);
        assert_eq!(
            reopened
                .get_download(id)
                .unwrap()
                .unwrap()
                .conflict_resolution,
            ConflictResolution::Overwrite
        );
    }

    #[test]
    fn migrates_v2_database_with_pending_move_table() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("legacy-v2.db");
        create_legacy_database(&path, 2);
        let store = Store::open(&path).unwrap();
        let id = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        let loaded = store.get_download(id).unwrap().unwrap();
        assert_eq!(loaded.conflict_resolution, ConflictResolution::Ask);
        assert!(store.list_pending_moves().unwrap().is_empty());
    }
}
