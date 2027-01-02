use super::PrintBackend;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    path::Path,
    sync::Mutex,
};

const CAPACITY: usize = 2000;
static EVENTS: Mutex<VecDeque<Value>> = Mutex::new(VecDeque::new());

/// 保留最近的结构化打印诊断；不记录文档地址、内容或认证配置。
#[cfg(any(test, target_os = "windows"))]
pub(super) fn record(operation: &str, printer: &str, stage: &str, details: Value) {
    let entry = event(operation, printer, stage, details);
    log::info!(target: "print_bridge::paper_diagnostics", "{entry}");
    push(
        &mut EVENTS.lock().unwrap_or_else(|error| error.into_inner()),
        entry,
    );
}

/// 查询阶段保留在本地报告中，不把队列名写入启动日志。
pub fn record_query(operation: &str, printer: &str, stage: &str, elapsed_ms: u128) {
    let entry = event(
        operation,
        printer,
        stage,
        json!({ "elapsed_ms": elapsed_ms }),
    );
    push(
        &mut EVENTS.lock().unwrap_or_else(|error| error.into_inner()),
        entry,
    );
}

/// 主进程和驱动进程共用报告中的事件格式。
fn event(operation: &str, printer: &str, stage: &str, details: Value) -> Value {
    json!({
        "time": super::submitted_at_rfc3339(),
        "operation": operation,
        "printer": printer,
        "stage": stage,
        "details": details,
    })
}

/// 按容量丢弃最早的诊断事件。
fn push(events: &mut VecDeque<Value>, entry: Value) {
    events.push_back(entry);
    while events.len() > CAPACITY {
        events.pop_front();
    }
}

/// 返回当前进程中保留的诊断快照。
pub fn snapshot() -> Vec<Value> {
    EVENTS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .cloned()
        .collect()
}

/// 将隔离进程中的驱动探测事件保留在桌面端的诊断报告中。
#[cfg(windows)]
pub(super) fn append_worker_events(entries: Vec<Value>) {
    let mut events = EVENTS.lock().unwrap_or_else(|error| error.into_inner());
    for entry in entries {
        push(&mut events, entry);
    }
}

/// 把平台探测结果转换为可序列化的成功或失败记录。
fn outcome<T: Serialize, E: std::fmt::Display>(result: Result<T, E>) -> Value {
    match result {
        Ok(value) => json!({ "ok": true, "value": value }),
        Err(error) => json!({ "ok": false, "error": error.to_string() }),
    }
}

/// 收集近期事件并重新只读探测纸型，单台打印机失败不阻止报告生成。
pub fn collect_report(backend: &dyn PrintBackend) -> Value {
    // 先保存现场，避免重新探测的事件淘汰导致失败的原始记录。
    let recent_events = snapshot();
    // 报告中的同步探测无法中断，等设置页成功刷新后再访问曾经卡住的驱动。
    let mut timed_out = HashSet::new();
    for event in &recent_events {
        let Some(printer) = event["printer"].as_str() else {
            continue;
        };
        match event["stage"].as_str() {
            Some("query_timeout") => {
                timed_out.insert(printer);
            }
            Some("query_completed") => {
                timed_out.remove(printer);
            }
            _ => {}
        }
    }
    let printers = backend.list_printers();
    let papers = printers.as_ref().map(|printers| {
        printers.iter().map(|printer| {
            let papers = if timed_out.contains(printer.name.as_str()) {
                json!({ "ok": false, "error": "Previous paper query timed out; skipped driver probe" })
            } else {
                outcome(backend.list_papers(&printer.name))
            };
            json!({ "printer": printer.name, "papers": papers })
        }).collect::<Vec<_>>()
    }).unwrap_or_default();
    #[cfg(target_os = "windows")]
    let environment = outcome(super::windows::diagnostic_environment());
    #[cfg(not(target_os = "windows"))]
    let environment = json!({});
    json!({
        "schema_version": 1,
        "app_version": env!("CARGO_PKG_VERSION"),
        "generated_at": super::submitted_at_rfc3339(),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "environment": environment,
        "printers": outcome(printers),
        "paper_probes": papers,
        "recent_events": recent_events,
        "events_after_probe": snapshot(),
        "event_capacity": CAPACITY,
        "retention": "Recent events from the current process only; oldest events are discarded at capacity.",
    })
}

/// 将诊断报告写入用户选择的 JSON 文件。
pub fn export_report(path: &Path, backend: &dyn PrintBackend) -> std::io::Result<()> {
    let report = collect_report(backend);
    std::fs::write(path, serde_json::to_vec_pretty(&report)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printing::{
        PaperInfo, PrintError, PrintOptions, PrintResult, PrintSubmission, PrinterInfo,
    };

    struct FailingBackend {
        discovery_failure: bool,
    }
    impl PrintBackend for FailingBackend {
        fn list_printers(&self) -> PrintResult<Vec<PrinterInfo>> {
            if self.discovery_failure {
                Err(PrintError::PrinterNotFound("test printer".into()))
            } else {
                Ok(vec![
                    PrinterInfo::new("broken".into(), false),
                    PrinterInfo::new("working".into(), true),
                ])
            }
        }
        fn list_papers(&self, printer: &str) -> PrintResult<Vec<PaperInfo>> {
            if printer == "broken" {
                Err(PrintError::PaperNotFound("70 x 45 mm".into()))
            } else {
                Ok(vec![PaperInfo {
                    id: "256".into(),
                    name: "Label".into(),
                    width_mm: 70.0,
                    height_mm: 45.0,
                }])
            }
        }
        fn print_pdf(&self, _: &Path, _: &PrintOptions) -> PrintResult<PrintSubmission> {
            unreachable!()
        }
        fn print_raw(
            &self,
            _: &[u8],
            _: &super::super::RawPrintOptions,
        ) -> PrintResult<PrintSubmission> {
            unreachable!()
        }
    }

    #[test]
    fn retains_latest_events_in_order() {
        let mut events = VecDeque::new();
        for index in 0..CAPACITY + 2 {
            push(&mut events, json!(index));
        }
        assert_eq!(events.len(), CAPACITY);
        assert_eq!(events.front(), Some(&json!(2)));
        assert_eq!(events.back(), Some(&json!(CAPACITY + 1)));
    }

    #[test]
    fn exports_valid_report_even_when_printer_discovery_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        export_report(
            &path,
            &FailingBackend {
                discovery_failure: true,
            },
        )
        .unwrap();
        let report: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(report["printers"]["ok"], false);
        assert!(report["printers"]["error"]
            .as_str()
            .unwrap()
            .contains("test printer"));
        assert_eq!(report["paper_probes"], json!([]));
        assert!(report.get("app_version").is_some());
        assert!(report.get("config").is_none());
    }

    #[test]
    fn exported_report_keeps_timeout_and_skips_that_driver_until_refresh_succeeds() {
        let operation = uuid::Uuid::now_v7().to_string();
        record_query(&operation, "broken", "query_started", 0);
        record_query(&operation, "broken", "query_timeout", 15000);
        let backend = FailingBackend {
            discovery_failure: false,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("timeout.json");
        export_report(&path, &backend).unwrap();
        let report: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(report["recent_events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["operation"] == operation
                && event["stage"] == "query_timeout"
                && event["details"]["elapsed_ms"] == 15000));
        assert!(report["paper_probes"][0]["papers"]["error"]
            .as_str()
            .unwrap()
            .contains("timed out"));
        assert_eq!(report["paper_probes"][1]["papers"]["ok"], true);
        record_query("retry", "broken", "query_completed", 10);
        let retry = collect_report(&backend);
        assert!(retry["paper_probes"][0]["papers"]["error"]
            .as_str()
            .unwrap()
            .contains("70 x 45 mm"));
    }

    #[test]
    fn keeps_failure_evidence_and_continues_after_one_printer_fails() {
        let operation = uuid::Uuid::now_v7().to_string();
        record(
            &operation,
            "broken",
            "paper_match_failed",
            json!({"width_mm": 70, "height_mm": 45}),
        );
        let backend = FailingBackend {
            discovery_failure: false,
        };
        let report = collect_report(&backend);
        assert_eq!(report["paper_probes"][0]["papers"]["ok"], false);
        assert_eq!(
            report["paper_probes"][1]["papers"]["value"][0]["width_mm"],
            70.0
        );
        assert!(report["recent_events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["operation"] == operation));
        let dir = tempfile::tempdir().unwrap();
        assert!(export_report(dir.path(), &backend).is_err());
    }
}
