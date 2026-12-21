//! Independent submission receipts, spooler observations and device snapshots.
use serde::{Deserialize, Serialize};

macro_rules! values {
    ($name:ident, $($variant:ident),+) => {
        #[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
        #[serde(rename_all="snake_case")]
        pub enum $name { $($variant),+ }
    }
}
values!(Submission, Pending, Submitted, Rejected, Uncertain);
values!(
    Progress, Queued, Preparing, Submitted, Printing, Blocked, Completed, Cancelled, Failed,
    Unknown
);
values!(Tracking, Active, Unsupported, Stopped);
values!(Source, Agent, WindowsSpooler, Cups, Ipp, Snmp);
values!(Confirmation, Agent, Spooler, Device);
values!(Reachability, Reachable, Unreachable, Unknown);
values!(DeviceState, Idle, Processing, Stopped, Unknown);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub status: Progress,
    pub source: Source,
    pub reasons: Vec<String>,
    pub total_pages: Option<u32>,
    pub printed_pages: Option<u32>,
    pub outcome: Option<String>,
}
impl Observation {
    /// Unknown counts stay null, even for completed jobs.
    pub fn new(status: Progress, source: Source) -> Self {
        Self {
            status,
            source,
            reasons: vec![],
            total_pages: None,
            printed_pages: None,
            outcome: None,
        }
    }
    /// Only explicit job evidence can terminate a live observation.
    pub fn terminal(&self) -> bool {
        matches!(
            self.status,
            Progress::Completed | Progress::Cancelled | Progress::Failed
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobEvent {
    pub schema_version: u8,
    pub event_id: String,
    pub attempt_id: String,
    pub request_id: String,
    pub batch_id: Option<String>,
    pub job_id: String,
    pub printer_id: String,
    pub device_id: Option<String>,
    pub backend: Option<String>,
    pub system_job_id: Option<String>,
    pub submission: Submission,
    pub confirmation: Confirmation,
    pub tracking: Tracking,
    #[serde(flatten)]
    pub observation: Observation,
    pub seq: u64,
    pub occurred_at: String,
    pub observed_at: String,
    pub stale: bool,
    pub submitted_at: Option<String>,
    pub tracking_ended_at: Option<String>,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrinterSnapshot {
    pub printer_id: String,
    pub source: Source,
    pub observed_at: String,
    pub stale: bool,
    pub reachability: Reachability,
    pub state: DeviceState,
    pub accepting_jobs: Option<bool>,
    pub queued_jobs: Option<u32>,
    pub reasons: Vec<String>,
    pub error: Option<String>,
    pub device_job_confirmation: bool,
}

/// The backend must verify both the queue and the agent-generated spool token.
pub enum Probe {
    Observed(Observation),
    Unavailable,
    Missing,
    IdentityMismatch,
    Unsupported,
}

/// Called only for a validated start receipt, never for a diagnostic trace.
pub struct SubmitContext<'a> {
    pub attempt_id: &'a str,
    pub started: &'a (dyn Fn(String) + Send + Sync),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub endpoint: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub secret: String,
}
impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Link(<private>)")
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeviceAction {
    Inspect {},
    Save { link: Link },
    Disable {},
    Refresh {},
    Test { link: Link },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceReport {
    pub agent_online: bool,
    pub endpoint: Option<String>,
    pub username: Option<String>,
    pub has_secret: bool,
    pub system: Option<PrinterSnapshot>,
    pub device: Option<PrinterSnapshot>,
}
