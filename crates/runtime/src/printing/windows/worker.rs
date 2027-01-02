use super::{
    gdi, hidden_command, pdfium::Document, record, submitted_at_rfc3339, PrintError, PrintOptions,
    PrintResult, PrintSubmission,
};
use crate::printing::transport::{self, failure, Event, MAX_FRAME};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Serialize, Deserialize)]
struct Request {
    #[serde(default)]
    attempt_id: String,
    path: PathBuf,
    options: PrintOptions,
}

/// 发送一条完整消息，提交前必须确认管道仍可写。
fn emit(event: Event) -> PrintResult<()> {
    let mut out = io::stdout().lock();
    let message = serde_json::to_string(&event).map_err(failure)?;
    writeln!(out, "{message}")
        .and_then(|_| out.flush())
        .map_err(failure)
}

/// 在子进程完成 PDF 加载、驱动查询和作业提交。
fn print() -> PrintResult<()> {
    let request: Request = serde_json::from_reader(io::stdin().take(MAX_FRAME)).map_err(failure)?;
    if request.options.copies == 0
        || request.options.printer_name.trim().is_empty()
        || request.options.printer_name.contains('\0')
    {
        return Err(failure("invalid print request"));
    }
    let dll = std::env::current_exe()
        .map_err(failure)?
        .with_file_name("pdfium.dll");
    let document = Document::open(&dll, &request.path)?;
    gdi::print(&document, &request.options, &mut emit, &request.attempt_id)
}

/// 桌面进程在 Tauri 初始化前调用，只读取父进程提供的一个本地作业。
pub fn run_print_worker() -> i32 {
    let result = match print() {
        Ok(()) => return 0,
        Err(PrintError::PrinterNotFound(name)) => Event::MissingPrinter(name),
        Err(PrintError::PaperNotFound(name)) => Event::MissingPaper(name),
        Err(PrintError::DuplexNotSupported) => Event::DuplexNotSupported,
        Err(PrintError::ColorModeNotSupported) => Event::ColorModeNotSupported,
        Err(error) => Event::Failed(error.to_string()),
    };
    if emit(result).is_ok() {
        0
    } else {
        1
    }
}

/// 启动单次打印，只有收到匹配的最终确认才向队列返回成功。
pub(super) fn submit(
    exe: &Path,
    path: &Path,
    options: &PrintOptions,
    ctx: &print_bridge_core::tracking::SubmitContext<'_>,
) -> PrintResult<PrintSubmission> {
    let operation = uuid::Uuid::now_v7().to_string();
    let mut trace =
        |stage: &str, details: Value| record(&operation, &options.printer_name, stage, details);
    trace(
        "print_request",
        json!({"width_mm":options.paper.width_mm,"height_mm":options.paper.height_mm,"copies":options.copies}),
    );
    let request = serde_json::to_vec(&Request {
        attempt_id: ctx.attempt_id.into(),
        path: path.to_owned(),
        options: options.clone(),
    })
    .map_err(failure)?;
    if request.len() as u64 >= MAX_FRAME || !exe.is_absolute() {
        return Err(failure("invalid worker path or request size"));
    }
    let result = transport::execute(
        hidden_command(exe).arg("--print-worker"),
        request,
        TIMEOUT,
        &mut trace,
        ctx.started,
    );
    match result {
        Ok(id) => {
            trace(
                "submission_result",
                json!({"success":true,"system_job_id":id}),
            );
            Ok(PrintSubmission {
                submitted_at: submitted_at_rfc3339(),
                backend: "windows-pdfium".into(),
                system_job_id: Some(id.to_string()),
                tracking_supported: true,
            })
        }
        Err(error) => {
            trace("submission_failed", json!({"error":error.to_string()}));
            Err(error)
        }
    }
}
