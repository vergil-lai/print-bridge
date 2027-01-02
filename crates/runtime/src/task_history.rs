use crate::tracking::Attempt;
use rusqlite::{params, Connection};
use std::{
    path::Path,
    sync::{Mutex, MutexGuard},
};

pub use print_bridge_core::activity::{
    TaskHistoryEvent, TaskHistoryJob, TaskHistorySource, TaskHistoryStatus,
};

/// 桌面列表按排序边界翻页，或按唯一键更新正在查看的任务。
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskHistoryQuery {
    Latest,
    Before {
        updated_at: String,
        job_id: String,
        row_key: String,
    },
    Rows(Vec<String>),
}

/// 保留数据库唯一键，区分尚未生成跟踪事件的重复提交。
#[derive(Debug, serde::Serialize)]
pub struct TaskHistoryRow {
    pub row_key: String,
    #[serde(flatten)]
    pub job: TaskHistoryJob,
}

/// 本地任务历史 SQLite 存储。
#[derive(Debug)]
pub struct TaskHistoryStore {
    conn: Mutex<Connection>,
}

/// 写入任务历史时使用的新事件输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskHistoryEvent<'a> {
    pub job_id: &'a str,
    pub request_id: Option<&'a str>,
    pub batch_id: Option<&'a str>,
    pub source: TaskHistorySource,
    pub status: TaskHistoryStatus,
    pub message: Option<&'a str>,
    pub printer_name: Option<&'a str>,
    pub paper_name: Option<&'a str>,
    pub copies: Option<u16>,
    pub occurred_at: &'a str,
}

impl TaskHistoryStore {
    /// 打开或创建磁盘上的任务历史数据库。
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    /// 打开仅用于测试或临时运行的内存任务历史数据库。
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

    fn lock_conn(&self) -> rusqlite::Result<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| rusqlite::Error::InvalidQuery)
    }

    /// 记录任务状态事件，并同步更新任务摘要。
    pub fn record_event(&self, event: &NewTaskHistoryEvent<'_>) -> rusqlite::Result<()> {
        self.record_for(None, event)
    }

    /// Key new jobs by submission attempt, keeping the legacy API for old records.
    pub(crate) fn record_for(
        &self,
        attempt: Option<&str>,
        event: &NewTaskHistoryEvent<'_>,
    ) -> rusqlite::Result<()> {
        self.record_for_profile(attempt, event, None)
    }

    /// 只在首次入队写入生效的方案，状态更新不能覆盖历史快照。
    pub(crate) fn record_for_profile(
        &self,
        attempt: Option<&str>,
        event: &NewTaskHistoryEvent<'_>,
        profile: Option<String>,
    ) -> rusqlite::Result<()> {
        let key = attempt
            .map(str::to_owned)
            .unwrap_or_else(|| format!("legacy/{}", event.job_id));
        let mut conn = self.lock_conn()?;
        let transaction = conn.transaction()?;
        if attempt.is_some()
            && event.status != TaskHistoryStatus::Queued
            && !transaction
                .prepare("SELECT 1 FROM task_history_jobs WHERE row_key=?1 AND hidden=0")?
                .exists([&key])?
        {
            return Ok(());
        }
        let finished_at = if event.status.is_terminal() {
            Some(event.occurred_at)
        } else {
            None
        };

        transaction.execute(
            "INSERT INTO task_history_events (
                job_id, status, message, occurred_at, attempt_id
            ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                event.job_id,
                event.status.as_str(),
                event.message,
                event.occurred_at,
                attempt
            ],
        )?;

        transaction.execute(
            "INSERT INTO task_history_jobs (
                job_id, request_id, batch_id, source, current_status, current_message,
                printer_name, paper_name, copies, created_at, updated_at, finished_at, row_key, profile_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12, ?13)
            ON CONFLICT(row_key) DO UPDATE SET
                request_id = COALESCE(excluded.request_id, task_history_jobs.request_id),
                batch_id = COALESCE(excluded.batch_id, task_history_jobs.batch_id),
                source = excluded.source,
                current_status = excluded.current_status,
                current_message = excluded.current_message,
                printer_name = COALESCE(excluded.printer_name, task_history_jobs.printer_name),
                paper_name = COALESCE(excluded.paper_name, task_history_jobs.paper_name),
                copies = COALESCE(excluded.copies, task_history_jobs.copies),
                updated_at = excluded.updated_at,
                finished_at = CASE WHEN task_history_jobs.observing=1 THEN NULL ELSE COALESCE(excluded.finished_at, task_history_jobs.finished_at) END",
            params![
                event.job_id,
                event.request_id,
                event.batch_id,
                event.source.as_str(),
                event.status.as_str(),
                event.message,
                event.printer_name,
                event.paper_name,
                event.copies,
                event.occurred_at,
                finished_at,key,profile,
            ],
        )?;

        transaction.commit()
    }

    /// 按更新时间倒序读取最近任务摘要。
    pub fn recent_jobs(&self, limit: u32) -> rusqlite::Result<Vec<TaskHistoryJob>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT
                job_id, request_id, batch_id, source, current_status, current_message,
                printer_name, paper_name, copies, created_at, updated_at, finished_at, tracking_json, profile_json
            FROM task_history_jobs WHERE hidden=0
            ORDER BY updated_at DESC, job_id DESC
            LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], Self::row_to_job)?;

        rows.collect()
    }

    /// 从复合索引定位到上一页末尾，翻页不扫描或反序列化前面的任务。
    pub fn query_jobs(
        &self,
        query: &TaskHistoryQuery,
        limit: u32,
    ) -> rusqlite::Result<Vec<TaskHistoryRow>> {
        const SELECT: &str = "SELECT
            job_id, request_id, batch_id, source, current_status, current_message,
            printer_name, paper_name, copies, created_at, updated_at, finished_at, tracking_json, profile_json,
            row_key FROM task_history_jobs WHERE hidden=0";
        const ORDER: &str = "ORDER BY updated_at DESC, job_id DESC, row_key DESC LIMIT ?1";
        let conn = self.lock_conn()?;
        let read = |row: &rusqlite::Row<'_>| {
            Ok(TaskHistoryRow {
                row_key: row.get(14)?,
                job: Self::row_to_job(row)?,
            })
        };
        let limit = limit.min(100);
        match query {
            TaskHistoryQuery::Latest => conn
                .prepare(&format!("{SELECT} {ORDER}"))?
                .query_map([limit], read)?
                .collect(),
            TaskHistoryQuery::Before {
                updated_at,
                job_id,
                row_key,
            } => conn
                .prepare(&format!(
                    "{SELECT} AND (updated_at,job_id,row_key) < (?2,?3,?4) {ORDER}"
                ))?
                .query_map(params![limit, updated_at, job_id, row_key], read)?
                .collect(),
            TaskHistoryQuery::Rows(keys) => {
                let mut stmt = conn.prepare(&format!("{SELECT} AND row_key=?1"))?;
                let mut rows = Vec::new();
                for key in keys.iter().take(limit as usize) {
                    if let Some(row) = stmt.query([key])?.next()? {
                        rows.push(read(row)?);
                    }
                }
                Ok(rows)
            }
        }
    }

    /// 按任务号查询最近一次打印，旧版事件的 attempt_id 为空。
    pub fn events_for_job(&self, job_id: &str) -> rusqlite::Result<Vec<TaskHistoryEvent>> {
        self.query_events(job_id, None, true)
    }

    /// 精确读取选中的一次打印，None 仅表示迁移前的历史行。
    pub fn events_for_attempt(
        &self,
        job_id: &str,
        attempt_id: Option<&str>,
    ) -> rusqlite::Result<Vec<TaskHistoryEvent>> {
        self.query_events(job_id, attempt_id, false)
    }

    /// 在同一条查询中确定打印尝试和事件，避免并发入队时混入另一条记录。
    fn query_events(
        &self,
        job_id: &str,
        attempt_id: Option<&str>,
        latest: bool,
    ) -> rusqlite::Result<Vec<TaskHistoryEvent>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, job_id, status, message, occurred_at
            FROM task_history_events
            WHERE job_id = ?1 AND attempt_id IS CASE WHEN ?3 THEN
                (SELECT attempt_id FROM task_history_events WHERE job_id=?1 ORDER BY id DESC LIMIT 1)
                ELSE ?2 END
            ORDER BY occurred_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![job_id, attempt_id, latest], Self::row_to_event)?;

        rows.collect()
    }

    /// 清空本地任务历史。
    pub fn clear(&self) -> rusqlite::Result<()> {
        let mut conn = self.lock_conn()?;
        let transaction = conn.transaction()?;
        transaction.execute("DELETE FROM task_history_events", [])?;
        // Keep only the live tracking checkpoint until the last observation. Delivery is independent.
        // A queued row can be cleared between the legacy receipt and its first tracking event.
        transaction.execute("DELETE FROM task_history_jobs WHERE observing=0 AND NOT
            (tracking_seq=0 AND current_status='queued' AND row_key NOT LIKE 'legacy/%' AND hidden=0)", [])?;
        transaction.execute(
            "UPDATE task_history_jobs SET hidden=1,current_message=NULL",
            [],
        )?;
        transaction.execute("DELETE FROM job_observations", [])?;
        transaction.commit()
    }

    fn initialize_schema(&self) -> rusqlite::Result<()> {
        let mut db = self.lock_conn()?;
        let conn = db.transaction()?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS task_history_jobs (
                job_id TEXT PRIMARY KEY,
                request_id TEXT NULL,
                batch_id TEXT NULL,
                source TEXT NOT NULL,
                current_status TEXT NOT NULL,
                current_message TEXT NULL,
                printer_name TEXT NULL,
                paper_name TEXT NULL,
                copies INTEGER NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                finished_at TEXT NULL
            );

            CREATE TABLE IF NOT EXISTS task_history_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id TEXT NOT NULL,
                status TEXT NOT NULL,
                message TEXT NULL,
                occurred_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_task_history_jobs_updated_at
            ON task_history_jobs (updated_at);

            CREATE INDEX IF NOT EXISTS idx_task_history_events_job_id
            ON task_history_events (job_id, occurred_at);
            ",
        )?;
        if !conn
            .prepare("SELECT 1 FROM pragma_table_info('task_history_jobs') WHERE name='row_key'")?
            .exists([])?
        {
            conn.execute_batch("
            ALTER TABLE task_history_jobs RENAME COLUMN job_id TO row_key;
            ALTER TABLE task_history_jobs ADD COLUMN job_id TEXT;
            UPDATE task_history_jobs SET job_id=row_key;
            UPDATE task_history_jobs SET row_key=CAST(row_key AS BLOB);
            UPDATE task_history_jobs SET row_key='legacy/'||job_id, finished_at=CASE WHEN current_status='submitted' THEN NULL ELSE finished_at END;
            ALTER TABLE task_history_jobs ADD COLUMN tracking_json TEXT;
            ALTER TABLE task_history_jobs ADD COLUMN tracking_seq INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE task_history_jobs ADD COLUMN observing INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE task_history_events ADD COLUMN attempt_id TEXT;
            ")?;
        }
        conn.execute_batch("CREATE INDEX IF NOT EXISTS idx_attempt_active ON task_history_jobs(observing);
            CREATE TABLE IF NOT EXISTS submission_receipts(
              attempt_id TEXT PRIMARY KEY,job_id TEXT NOT NULL,request_id TEXT NOT NULL,batch_id TEXT,success INTEGER NOT NULL,occurred_at TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS job_observations(
                attempt_id TEXT NOT NULL, seq INTEGER NOT NULL, detail TEXT NOT NULL,PRIMARY KEY(attempt_id,seq));
            CREATE TABLE IF NOT EXISTS job_outbox(
              event_id TEXT PRIMARY KEY, target TEXT NOT NULL, attempt_id TEXT NOT NULL, seq INTEGER NOT NULL,
              payload TEXT NOT NULL, retries INTEGER NOT NULL DEFAULT 0, due INTEGER NOT NULL DEFAULT 0,
              UNIQUE(attempt_id,seq));
            CREATE INDEX IF NOT EXISTS idx_job_outbox_due ON job_outbox(target,due);")?;
        if !conn
            .prepare(
                "SELECT 1 FROM pragma_table_info('task_history_jobs') WHERE name='profile_json'",
            )?
            .exists([])?
        {
            conn.execute(
                "ALTER TABLE task_history_jobs ADD COLUMN profile_json TEXT",
                [],
            )?;
        }
        if !conn
            .prepare("SELECT 1 FROM pragma_table_info('task_history_jobs') WHERE name='hidden'")?
            .exists([])?
        {
            conn.execute(
                "ALTER TABLE task_history_jobs ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_visible_history_page
             ON task_history_jobs(updated_at DESC, job_id DESC, row_key DESC) WHERE hidden=0;",
        )?;
        if !conn
            .prepare("SELECT 1 FROM pragma_table_info('submission_receipts') WHERE name='target'")?
            .exists([])?
        {
            conn.execute(
                "ALTER TABLE submission_receipts ADD COLUMN target TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        if !conn
            .prepare(
                "SELECT 1 FROM pragma_table_info('submission_receipts') WHERE name='error_code'",
            )?
            .exists([])?
        {
            conn.execute(
                "ALTER TABLE submission_receipts ADD COLUMN error_code TEXT",
                [],
            )?;
        }
        conn.commit()
    }

    /// Store the observation and callback atomically. An update cannot resurrect cleared history.
    pub(crate) fn save_attempt(&self, a: &Attempt, report: bool) -> rusqlite::Result<bool> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;
        let e = &a.event;
        let finished = e
            .tracking_ended_at
            .as_deref()
            .filter(|_| e.tracking != print_bridge_core::tracking::Tracking::Unsupported);
        let serialized = serde_json::to_string(a).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let changed=tx.execute("UPDATE task_history_jobs SET tracking_json=?1,tracking_seq=?2,observing=?3,updated_at=?4,finished_at=?5 WHERE row_key=?6 AND tracking_seq<?2",
            params![serialized,e.seq as i64,a.active(),e.occurred_at,finished,e.attempt_id])?;
        if changed == 0 {
            return Ok(false);
        }
        use print_bridge_core::tracking::Submission;
        if a.remote
            && matches!(e.submission, Submission::Submitted | Submission::Rejected)
            && e.confirmation == print_bridge_core::tracking::Confirmation::Agent
            && !e.stale
            && matches!(
                e.observation.status,
                print_bridge_core::tracking::Progress::Submitted
                    | print_bridge_core::tracking::Progress::Failed
            )
        {
            tx.execute(
                "INSERT OR IGNORE INTO submission_receipts
                 (attempt_id,job_id,request_id,batch_id,success,occurred_at,target,error_code)
                 VALUES (?,?,?,?,?,?,?,?)",
                params![
                    e.attempt_id,
                    e.job_id,
                    e.request_id,
                    e.batch_id,
                    e.submission == Submission::Submitted,
                    e.occurred_at,
                    a.receipt_target,
                    a.error_code()
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO job_observations SELECT ?1,?2,?3 WHERE EXISTS (SELECT 1 FROM task_history_jobs WHERE row_key=?1 AND hidden=0)",
            params![
                e.attempt_id,
                e.seq as i64,
                serde_json::to_string(e).map_err(|_| rusqlite::Error::InvalidQuery)?
            ],
        )?;
        if let Some(target) = a.target.as_ref().filter(|_| report && a.remote) {
            tx.execute(
                "INSERT INTO job_outbox(event_id,target,attempt_id,seq,payload) VALUES (?,?,?,?,?)",
                params![
                    e.event_id,
                    target,
                    e.attempt_id,
                    e.seq as i64,
                    a.payload("job_status").to_string()
                ],
            )?;
        }
        if !a.active() {
            tx.execute(
                "DELETE FROM task_history_jobs WHERE row_key=? AND hidden=1",
                [&e.attempt_id],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Reconcile across the two independent SQLite databases. The legacy unique index makes replay safe.
    pub(crate) fn compensate(
        &self,
        store: &crate::remote_store::RemoteStore,
    ) -> rusqlite::Result<()> {
        use crate::remote_store::{NewRemoteStatusEvent, RemoteReportStatus};
        let conn = self.lock_conn()?;
        let mut stmt=conn.prepare("SELECT attempt_id,job_id,request_id,batch_id,success,occurred_at,target,error_code FROM submission_receipts LIMIT 64")?;
        let mut rows = stmt.query([])?;
        let mut done = Vec::<String>::new();
        while let Some(row) = rows.next()? {
            let time: String = row.get(5)?;
            store.insert_status_at(
                &NewRemoteStatusEvent {
                    job_id: &row.get::<_, String>(1)?,
                    request_id: &row.get::<_, String>(2)?,
                    batch_id: row.get::<_, Option<String>>(3)?.as_deref(),
                    status: if row.get::<_, bool>(4)? {
                        RemoteReportStatus::Success
                    } else {
                        RemoteReportStatus::Failed
                    },
                    message: row.get::<_, Option<String>>(7)?.as_deref(),
                    occurred_at: &time,
                    next_retry_at: &time,
                },
                &row.get::<_, String>(6)?,
            )?;
            done.push(row.get(0)?);
        }
        drop(rows);
        for id in done {
            conn.execute("DELETE FROM submission_receipts WHERE attempt_id=?", [id])?;
        }
        Ok(())
    }

    /// Local history is scoped to a single submission, not a reused business ID.
    pub fn observations(
        &self,
        id: &str,
    ) -> rusqlite::Result<Vec<print_bridge_core::tracking::JobEvent>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT detail FROM job_observations WHERE attempt_id=? ORDER BY seq DESC LIMIT 500",
        )?;
        let rows = stmt.query_map([id], |r| r.get::<_, String>(0))?;
        rows.map(|s| serde_json::from_str(&s?).map_err(|_| rusqlite::Error::InvalidQuery))
            .collect()
    }

    /// Startup recovery never requeues the original document.
    pub(crate) fn unfinished(&self) -> rusqlite::Result<Vec<Attempt>> {
        let conn = self.lock_conn()?;
        let mut stmt=conn.prepare("SELECT tracking_json FROM task_history_jobs WHERE observing=1 ORDER BY rowid LIMIT 512")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|s| serde_json::from_str(&s?).map_err(|_| rusqlite::Error::InvalidQuery))
            .collect()
    }

    /// Only one due event per attempt may be in flight.
    pub(crate) fn pending_details(
        &self,
        target: &str,
        now: i64,
    ) -> rusqlite::Result<Vec<(String, String)>> {
        let conn = self.lock_conn()?;
        let mut stmt=conn.prepare("SELECT event_id,payload FROM job_outbox o WHERE target=? AND due<=? AND NOT EXISTS
           (SELECT 1 FROM job_outbox p WHERE p.attempt_id=o.attempt_id AND p.seq<o.seq) ORDER BY rowid LIMIT 16")?;
        let rows = stmt.query_map(params![target, now], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// Retry the exact payload, never regenerate an event identifier.
    pub(crate) fn sent_detail(
        &self,
        id: &str,
        success: bool,
        due: i64,
        max: u32,
    ) -> rusqlite::Result<()> {
        let conn = self.lock_conn()?;
        if success {
            conn.execute("DELETE FROM job_outbox WHERE event_id=?", [id])?;
        } else {
            conn.execute(
                "UPDATE job_outbox SET retries=retries+1,due=? WHERE event_id=?",
                params![due, id],
            )?;
            if conn.execute(
                "DELETE FROM job_outbox WHERE event_id=? AND retries>=?",
                params![id, max],
            )? > 0
            {
                log::warn!("job_status delivery exhausted for {id}");
            }
        }
        Ok(())
    }

    fn row_to_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskHistoryJob> {
        let source: String = row.get(3)?;
        let current_status: String = row.get(4)?;

        Ok(TaskHistoryJob {
            job_id: row.get(0)?,
            request_id: row.get(1)?,
            batch_id: row.get(2)?,
            source: TaskHistorySource::from_storage_str(&source)
                .ok_or(rusqlite::Error::InvalidQuery)?,
            current_status: TaskHistoryStatus::from_storage_str(&current_status)
                .ok_or(rusqlite::Error::InvalidQuery)?,
            current_message: row.get(5)?,
            printer_name: row.get(6)?,
            paper_name: row.get(7)?,
            copies: row.get(8)?,
            created_at: row.get(9)?,
            updated_at: row.get(10)?,
            finished_at: row.get(11)?,
            profile: row
                .get::<_, Option<String>>(13)?
                .and_then(|s| serde_json::from_str(&s).ok()),
            tracking: row
                .get::<_, Option<String>>(12)?
                .and_then(|v| serde_json::from_str::<Attempt>(&v).ok())
                .map(|v| v.event),
        })
    }

    fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskHistoryEvent> {
        let status: String = row.get(2)?;

        Ok(TaskHistoryEvent {
            id: row.get(0)?,
            job_id: row.get(1)?,
            status: TaskHistoryStatus::from_storage_str(&status)
                .ok_or(rusqlite::Error::InvalidQuery)?,
            message: row.get(3)?,
            occurred_at: row.get(4)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event<'a>(
        job_id: &'a str,
        status: TaskHistoryStatus,
        occurred_at: &'a str,
    ) -> NewTaskHistoryEvent<'a> {
        NewTaskHistoryEvent {
            job_id,
            request_id: Some("request-1"),
            batch_id: Some("batch-1"),
            source: TaskHistorySource::WebSocket,
            status,
            message: Some("queued"),
            printer_name: Some("Office Printer"),
            paper_name: Some("A4"),
            copies: Some(2),
            occurred_at,
        }
    }

    #[test]
    fn history_pages_keep_ties_and_survive_changes_at_the_head() {
        let store = TaskHistoryStore::open_in_memory().unwrap();
        let task = event("same", TaskHistoryStatus::Queued, "2026-07-06T10:00:00Z");
        for key in ["a", "b", "c", "d"] {
            store.record_for(Some(key), &task).unwrap();
        }
        let page = store.query_jobs(&TaskHistoryQuery::Latest, 2).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].row_key, "d");
        let last = &page[1];
        let cursor = TaskHistoryQuery::Before {
            updated_at: last.job.updated_at.clone(),
            job_id: last.job.job_id.clone(),
            row_key: last.row_key.clone(),
        };
        store
            .record_event(&event(
                "new",
                TaskHistoryStatus::Queued,
                "2026-07-06T10:00:01Z",
            ))
            .unwrap();
        store
            .record_for(
                Some("c"),
                &event("same", TaskHistoryStatus::Printing, "2026-07-06T10:00:02Z"),
            )
            .unwrap();
        let older = store.query_jobs(&cursor, 2).unwrap();
        assert_eq!(
            older
                .iter()
                .map(|row| row.row_key.as_str())
                .collect::<Vec<_>>(),
            ["b", "a"]
        );
        let visible = TaskHistoryQuery::Rows(vec!["c".into(), "absent".into()]);
        let updated = store.query_jobs(&visible, 2).unwrap();
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].job.current_status, TaskHistoryStatus::Printing);
        store.clear().unwrap();
        assert!(store.query_jobs(&cursor, 2).unwrap().is_empty());
        assert!(store.query_jobs(&visible, 2).unwrap().is_empty());
    }

    #[test]
    fn upserts_job_summary_when_event_is_recorded() {
        let store = TaskHistoryStore::open_in_memory().unwrap();
        store
            .record_event(&event(
                "job-1",
                TaskHistoryStatus::Queued,
                "2026-07-06T10:00:00Z",
            ))
            .unwrap();

        store
            .record_event(&NewTaskHistoryEvent {
                job_id: "job-1",
                request_id: None,
                batch_id: None,
                source: TaskHistorySource::WebSocket,
                status: TaskHistoryStatus::Printing,
                message: Some("printing"),
                printer_name: None,
                paper_name: None,
                copies: None,
                occurred_at: "2026-07-06T10:01:00Z",
            })
            .unwrap();

        let jobs = store.recent_jobs(10).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_id, "job-1");
        assert_eq!(jobs[0].request_id.as_deref(), Some("request-1"));
        assert_eq!(jobs[0].batch_id.as_deref(), Some("batch-1"));
        assert_eq!(jobs[0].current_status, TaskHistoryStatus::Printing);
        assert_eq!(jobs[0].current_message.as_deref(), Some("printing"));
        assert_eq!(jobs[0].printer_name.as_deref(), Some("Office Printer"));
        assert_eq!(jobs[0].paper_name.as_deref(), Some("A4"));
        assert_eq!(jobs[0].copies, Some(2));
        assert_eq!(jobs[0].created_at, "2026-07-06T10:00:00Z");
        assert_eq!(jobs[0].updated_at, "2026-07-06T10:01:00Z");

        let events = store.events_for_job("job-1").unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].status, TaskHistoryStatus::Queued);
        assert_eq!(events[1].status, TaskHistoryStatus::Printing);
    }

    #[test]
    fn terminal_status_sets_finished_at() {
        let store = TaskHistoryStore::open_in_memory().unwrap();
        store
            .record_event(&event(
                "job-1",
                TaskHistoryStatus::Queued,
                "2026-07-06T10:00:00Z",
            ))
            .unwrap();
        store
            .record_event(&NewTaskHistoryEvent {
                job_id: "job-1",
                request_id: None,
                batch_id: None,
                source: TaskHistorySource::WebSocket,
                status: TaskHistoryStatus::Completed,
                message: Some("completed"),
                printer_name: None,
                paper_name: None,
                copies: None,
                occurred_at: "2026-07-06T10:03:00Z",
            })
            .unwrap();

        let jobs = store.recent_jobs(10).unwrap();
        assert_eq!(jobs[0].finished_at.as_deref(), Some("2026-07-06T10:03:00Z"));
    }

    #[test]
    fn later_terminal_status_updates_finished_at() {
        let store = TaskHistoryStore::open_in_memory().unwrap();
        store
            .record_event(&event(
                "job-1",
                TaskHistoryStatus::Submitted,
                "2026-07-06T10:02:00Z",
            ))
            .unwrap();
        store
            .record_event(&event(
                "job-1",
                TaskHistoryStatus::Completed,
                "2026-07-06T10:05:00Z",
            ))
            .unwrap();

        let jobs = store.recent_jobs(10).unwrap();
        assert_eq!(jobs[0].finished_at.as_deref(), Some("2026-07-06T10:05:00Z"));
    }

    #[test]
    fn all_terminal_statuses_set_finished_at() {
        for status in [
            TaskHistoryStatus::Completed,
            TaskHistoryStatus::Failed,
            TaskHistoryStatus::Unknown,
            TaskHistoryStatus::Cancelled,
        ] {
            let store = TaskHistoryStore::open_in_memory().unwrap();
            store
                .record_event(&event("job-1", status, "2026-07-06T10:03:00Z"))
                .unwrap();

            let jobs = store.recent_jobs(10).unwrap();
            assert_eq!(jobs[0].finished_at.as_deref(), Some("2026-07-06T10:03:00Z"));
        }
    }

    #[test]
    fn source_literals_match_snake_case_serialization() {
        assert_eq!(TaskHistorySource::WebSocket.as_str(), "web_socket");
        assert_eq!(
            serde_json::to_string(&TaskHistorySource::WebSocket).unwrap(),
            "\"web_socket\""
        );
    }

    #[test]
    fn clear_removes_jobs_and_events() {
        let store = TaskHistoryStore::open_in_memory().unwrap();
        store
            .record_event(&event(
                "job-1",
                TaskHistoryStatus::Queued,
                "2026-07-06T10:00:00Z",
            ))
            .unwrap();

        store.clear().unwrap();

        assert!(store.recent_jobs(10).unwrap().is_empty());
        assert!(store.events_for_job("job-1").unwrap().is_empty());
    }
}
