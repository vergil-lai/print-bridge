pub use crate::tracking::destination;
use rusqlite::{params, Connection, OptionalExtension};
use std::{path::Path, sync::Mutex};
use uuid::Uuid;

/// 远程任务去重和状态回报事件的 SQLite 存储。
#[derive(Debug)]
pub struct RemoteStore {
    conn: Mutex<Connection>,
}

/// 回报给远程服务的任务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteReportStatus {
    Accepted,
    Success,
    Failed,
}

/// 远程状态事件的投递状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteDeliveryState {
    Pending,
    Delivered,
    Abandoned,
}

/// 状态回报投递失败后的重试决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryFailureOutcome {
    WillRetry,
    Abandoned,
}

/// 新远程任务的去重记录输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRemoteJob<'a> {
    pub request_id: &'a str,
    pub batch_id: Option<&'a str>,
    pub job_id: &'a str,
    pub first_seen_at: &'a str,
}

/// 新远程状态回报事件的写入输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRemoteStatusEvent<'a> {
    pub job_id: &'a str,
    pub request_id: &'a str,
    pub batch_id: Option<&'a str>,
    pub status: RemoteReportStatus,
    pub message: Option<&'a str>,
    pub occurred_at: &'a str,
    pub next_retry_at: &'a str,
}

/// 等待投递或已投递的远程状态回报事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteStatusEvent {
    pub event_id: String,
    pub job_id: String,
    pub request_id: String,
    pub batch_id: Option<String>,
    pub status: RemoteReportStatus,
    pub message: Option<String>,
    pub occurred_at: String,
    pub delivery_state: RemoteDeliveryState,
    pub retry_count: u32,
    pub next_retry_at: String,
    pub last_error: Option<String>,
}

/// Avoid storing device identifiers in the task database.
fn identity_hash(id: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(id.as_bytes()).into()
}

impl RemoteStore {
    /// 打开或创建磁盘上的远程任务存储。
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    /// 打开仅用于测试或临时运行的内存远程任务存储。
    pub fn open_in_memory() -> rusqlite::Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(conn: Connection) -> rusqlite::Result<Self> {
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.initialize_schema()?;
        Ok(store)
    }

    /// Remember automatic upgrades even if the original task URL is no longer configured.
    pub(crate) fn bind_anonymous_target(
        &self,
        previous: &crate::config::RemoteConfig,
        id: &str,
    ) -> rusqlite::Result<()> {
        let mut identified = previous.clone();
        identified.device_id = Some(id.to_owned());
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO remote_generated_ids (identity_hash) VALUES (?1)",
            [identity_hash(id)],
        )?;
        // A GET already in flight may create its first row after the configuration is saved.
        if previous
            .endpoint_url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
        {
            tx.execute(
                "INSERT INTO remote_target_aliases (target, original) VALUES (?1, ?2)",
                params![destination(&identified), destination(previous)],
            )?;
        }
        tx.commit()
    }

    /// Resolve only this URL's anonymous history and only for a locally generated identity.
    pub(crate) fn task_target(
        &self,
        config: &crate::config::RemoteConfig,
    ) -> rusqlite::Result<String> {
        let target = destination(config);
        let Some(id) = config.effective_device_id() else {
            return Ok(target);
        };
        let anonymous = destination(&crate::config::RemoteConfig {
            endpoint_url: config.endpoint_url.clone(),
            ..Default::default()
        });
        self.conn.lock().unwrap().query_row(
            "SELECT COALESCE(
                (SELECT original FROM remote_target_aliases WHERE target=?1),
                CASE WHEN EXISTS (SELECT 1 FROM remote_generated_ids WHERE identity_hash=?2)
                    AND (EXISTS (SELECT 1 FROM remote_jobs WHERE target=?3)
                      OR EXISTS (SELECT 1 FROM remote_status_events WHERE target=?3))
                    THEN ?3 ELSE ?1 END)",
            params![target, identity_hash(id), anonymous],
            |row| row.get(0),
        )
    }

    /// 记录远程任务并返回是否为首次出现。
    pub fn record_job_if_new(&self, job: &NewRemoteJob<'_>) -> rusqlite::Result<bool> {
        self.record_job_at(job, None)
    }
    /// Bind the dedup record to the original destination at acceptance.
    pub(crate) fn record_job_at(
        &self,
        job: &NewRemoteJob<'_>,
        target: Option<&str>,
    ) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().expect("remote store mutex poisoned");
        Self::insert_job(&conn, job, target)
    }

    /// 在同一事务中筛选新任务并预检队列，拒绝或写入失败时回滚全部去重记录。
    pub(crate) fn with_job_records<T, E: From<rusqlite::Error>>(
        &self,
        check: impl FnOnce(&Connection) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut conn = self.conn.lock().expect("remote store mutex poisoned");
        let tx = conn.transaction()?;
        let result = check(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    /// 使用当前连接或入队事务写入去重记录。
    pub(crate) fn insert_job(
        conn: &Connection,
        job: &NewRemoteJob<'_>,
        target: Option<&str>,
    ) -> rusqlite::Result<bool> {
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO remote_jobs (
                job_id, request_id, batch_id, status, first_seen_at, updated_at,target
            ) SELECT ?1,?2,?3,'queued',?4,?4,?5
             WHERE NOT EXISTS (SELECT 1 FROM remote_jobs WHERE target='' AND job_id=?1)",
            params![
                job.job_id,
                job.request_id,
                job.batch_id,
                job.first_seen_at,
                target.unwrap_or_default()
            ],
        )?;

        Ok(inserted == 1)
    }

    /// 插入待投递的远程状态事件。
    pub fn insert_status_event(
        &self,
        event: &NewRemoteStatusEvent<'_>,
    ) -> rusqlite::Result<Option<RemoteStatusEvent>> {
        self.insert_status_at(event, "")
    }

    pub fn insert_status_at(
        &self,
        event: &NewRemoteStatusEvent<'_>,
        target: &str,
    ) -> rusqlite::Result<Option<RemoteStatusEvent>> {
        let conn = self.conn.lock().expect("remote store mutex poisoned");
        Self::insert_status_locked(&conn, event, target)
    }

    /// 允许接收失败与去重记录在同一事务中持久化。
    pub(crate) fn insert_status_locked(
        conn: &Connection,
        event: &NewRemoteStatusEvent<'_>,
        target: &str,
    ) -> rusqlite::Result<Option<RemoteStatusEvent>> {
        let event_id = Uuid::now_v7().to_string();
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO remote_status_events (
                event_id, job_id, request_id, batch_id, status, message, occurred_at,
                delivery_state, delivered_at, retry_count, next_retry_at, last_error, target
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', NULL, 0, ?8, NULL, ?9)",
            params![
                event_id,
                event.job_id,
                event.request_id,
                event.batch_id,
                event.status.as_str(),
                event.message,
                event.occurred_at,
                event.next_retry_at,
                target
            ],
        )?;

        if inserted == 0 {
            return Ok(None);
        }

        Self::find_status_event_locked(conn, &event_id)
    }

    /// 读取到达重试时间的待投递状态事件。
    pub fn pending_status_events(
        &self,
        now: &str,
        limit: u32,
    ) -> rusqlite::Result<Vec<RemoteStatusEvent>> {
        self.pending_at(now, limit, None)
    }
    /// Filter before LIMIT so a previous destination cannot starve the current service.
    pub(crate) fn pending_at(
        &self,
        now: &str,
        limit: u32,
        target: Option<&str>,
    ) -> rusqlite::Result<Vec<RemoteStatusEvent>> {
        let conn = self.conn.lock().expect("remote store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT
                event_id, job_id, request_id, batch_id, status, message, occurred_at,
                delivery_state, retry_count, next_retry_at, last_error
            FROM remote_status_events
            WHERE delivery_state = 'pending' AND next_retry_at <= ?1 AND (?3 IS NULL OR target=?3)
            ORDER BY occurred_at ASC, event_id ASC
            LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit, target], Self::row_to_status_event)?;

        rows.collect()
    }

    /// 标记远程状态事件已成功投递。
    pub fn mark_delivered(&self, event_id: &str, delivered_at: &str) -> rusqlite::Result<()> {
        let conn = self.conn.lock().expect("remote store mutex poisoned");
        conn.execute(
            "UPDATE remote_status_events
            SET delivery_state = 'delivered', delivered_at = ?2, last_error = NULL
            WHERE event_id = ?1",
            params![event_id, delivered_at],
        )?;
        Ok(())
    }

    /// 记录状态事件投递失败，并判断是否继续重试。
    pub fn mark_delivery_failed(
        &self,
        event_id: &str,
        next_retry_at: &str,
        error: &str,
        max_retries: u32,
    ) -> rusqlite::Result<DeliveryFailureOutcome> {
        let conn = self.conn.lock().expect("remote store mutex poisoned");
        let retry_count: u32 = conn.query_row(
            "SELECT retry_count FROM remote_status_events WHERE event_id = ?1",
            params![event_id],
            |row| row.get(0),
        )?;
        let next_retry_count = retry_count.saturating_add(1);
        let outcome = if next_retry_count >= max_retries {
            DeliveryFailureOutcome::Abandoned
        } else {
            DeliveryFailureOutcome::WillRetry
        };
        let delivery_state = match outcome {
            DeliveryFailureOutcome::WillRetry => RemoteDeliveryState::Pending,
            DeliveryFailureOutcome::Abandoned => RemoteDeliveryState::Abandoned,
        };

        conn.execute(
            "UPDATE remote_status_events
            SET retry_count = ?2, next_retry_at = ?3, last_error = ?4, delivery_state = ?5
            WHERE event_id = ?1",
            params![
                event_id,
                next_retry_count,
                next_retry_at,
                error,
                delivery_state.as_str()
            ],
        )?;

        Ok(outcome)
    }

    /// 清理早于指定时间的已投递状态事件。
    pub fn cleanup_delivered_before(&self, cutoff: &str) -> rusqlite::Result<usize> {
        let conn = self.conn.lock().expect("remote store mutex poisoned");
        conn.execute(
            "DELETE FROM remote_status_events
            WHERE delivery_state = 'delivered' AND delivered_at < ?1",
            params![cutoff],
        )
    }

    fn initialize_schema(&self) -> rusqlite::Result<()> {
        let mut db = self.conn.lock().expect("remote store mutex poisoned");
        let tx = db.transaction()?;
        // Empty target quarantines pre-upgrade events. Never infer their owner from today's config.
        let legacy = tx
            .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='remote_jobs'")?
            .exists([])?
            && !tx
                .prepare(
                    "SELECT 1 FROM pragma_table_info('remote_status_events') WHERE name='target'",
                )?
                .exists([])?;
        if legacy {
            if !tx
                .prepare("SELECT 1 FROM pragma_table_info('remote_jobs') WHERE name='target'")?
                .exists([])?
            {
                tx.execute("ALTER TABLE remote_jobs ADD COLUMN target TEXT", [])?;
            }
            tx.execute_batch("
                ALTER TABLE remote_jobs RENAME TO previous_remote_jobs;
                DROP INDEX IF EXISTS idx_remote_status_events_job_status;
                ALTER TABLE remote_status_events ADD COLUMN target TEXT NOT NULL DEFAULT '';
                UPDATE remote_status_events SET target=COALESCE(
                  (SELECT target FROM previous_remote_jobs WHERE job_id=remote_status_events.job_id),'');
            ")?;
        }
        tx.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS remote_generated_ids (identity_hash BLOB PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS remote_target_aliases (
                target TEXT PRIMARY KEY, original TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS remote_jobs (
                job_id TEXT NOT NULL,
                request_id TEXT NOT NULL,
                batch_id TEXT NULL,
                status TEXT NOT NULL,
                first_seen_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                target TEXT NOT NULL,
                PRIMARY KEY(target,job_id)
            );
            CREATE TABLE IF NOT EXISTS remote_status_events (
                event_id TEXT PRIMARY KEY,
                job_id TEXT NOT NULL,
                request_id TEXT NOT NULL,
                batch_id TEXT NULL,
                status TEXT NOT NULL,
                message TEXT NULL,
                occurred_at TEXT NOT NULL,
                delivery_state TEXT NOT NULL DEFAULT 'pending',
                delivered_at TEXT NULL,
                retry_count INTEGER NOT NULL DEFAULT 0,
                next_retry_at TEXT NOT NULL,
                last_error TEXT NULL,
                target TEXT NOT NULL DEFAULT ''
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_remote_status_events_job_status
                ON remote_status_events (target, job_id, status);
            CREATE INDEX IF NOT EXISTS idx_remote_status_events_pending
                ON remote_status_events (delivery_state, next_retry_at);
        ",
        )?;
        if legacy {
            tx.execute_batch("
                INSERT INTO remote_jobs SELECT job_id,request_id,batch_id,status,first_seen_at,updated_at,
                    COALESCE(target,'') FROM previous_remote_jobs;
                DROP TABLE previous_remote_jobs;
            ")?;
        }
        tx.commit()
    }

    fn find_status_event_locked(
        conn: &Connection,
        event_id: &str,
    ) -> rusqlite::Result<Option<RemoteStatusEvent>> {
        conn.query_row(
            "SELECT
                event_id, job_id, request_id, batch_id, status, message, occurred_at,
                delivery_state, retry_count, next_retry_at, last_error
            FROM remote_status_events
            WHERE event_id = ?1",
            params![event_id],
            Self::row_to_status_event,
        )
        .optional()
    }

    fn row_to_status_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<RemoteStatusEvent> {
        let status: String = row.get(4)?;
        let delivery_state: String = row.get(7)?;

        Ok(RemoteStatusEvent {
            event_id: row.get(0)?,
            job_id: row.get(1)?,
            request_id: row.get(2)?,
            batch_id: row.get(3)?,
            status: RemoteReportStatus::from_str(&status)?,
            message: row.get(5)?,
            occurred_at: row.get(6)?,
            delivery_state: RemoteDeliveryState::from_str(&delivery_state)?,
            retry_count: row.get(8)?,
            next_retry_at: row.get(9)?,
            last_error: row.get(10)?,
        })
    }
}

impl RemoteReportStatus {
    /// 返回远程服务协议中使用的状态字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Success => "success",
            Self::Failed => "failed",
        }
    }

    fn from_str(value: &str) -> rusqlite::Result<Self> {
        match value {
            "accepted" => Ok(Self::Accepted),
            "success" => Ok(Self::Success),
            "failed" => Ok(Self::Failed),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }
}

impl RemoteDeliveryState {
    /// 返回数据库中使用的投递状态字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivered => "delivered",
            Self::Abandoned => "abandoned",
        }
    }

    fn from_str(value: &str) -> rusqlite::Result<Self> {
        match value {
            "pending" => Ok(Self::Pending),
            "delivered" => Ok(Self::Delivered),
            "abandoned" => Ok(Self::Abandoned),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_never_assigns_unknown_events_to_the_current_service() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.sqlite3");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("
          CREATE TABLE remote_jobs(job_id TEXT PRIMARY KEY,request_id TEXT,batch_id TEXT,status TEXT,first_seen_at TEXT,updated_at TEXT);
          CREATE TABLE remote_status_events(event_id TEXT PRIMARY KEY,job_id TEXT,request_id TEXT,batch_id TEXT,status TEXT,message TEXT,occurred_at TEXT,delivery_state TEXT,delivered_at TEXT,retry_count INTEGER,next_retry_at TEXT,last_error TEXT);
          CREATE UNIQUE INDEX idx_remote_status_events_job_status ON remote_status_events(job_id,status);
          INSERT INTO remote_jobs VALUES('old','r',NULL,'queued','t','t');
          INSERT INTO remote_status_events VALUES('e','old','r',NULL,'success',NULL,'t','pending',NULL,0,'0',NULL);
        ").unwrap();
        drop(db);
        for service in ["a", "b"] {
            let store = RemoteStore::open(&path).unwrap();
            assert!(store
                .pending_at("9999", 10, Some(service))
                .unwrap()
                .is_empty());
            assert_eq!(
                store.pending_status_events("9999", 10).unwrap()[0].event_id,
                "e"
            );
            assert!(!store
                .record_job_at(
                    &NewRemoteJob {
                        job_id: "old",
                        request_id: "r",
                        batch_id: None,
                        first_seen_at: "t"
                    },
                    Some(service)
                )
                .unwrap());
        }
    }
}
