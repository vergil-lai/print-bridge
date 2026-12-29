#![cfg(windows)]

use serde_json::json;
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

/// 使用真实 GUI 二进制的管道，不接触打印机，也不依赖已启动的 Agent。
#[test]
fn worker_reports_load_errors_without_launching_desktop() {
    let dir = tempfile::tempdir().unwrap();
    let worker = dir.path().join("PrintBridge.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_print-bridge-desktop"), &worker).unwrap();
    let path = dir.path().join("损坏的文件.pdf");
    std::fs::write(&path, b"invalid PDF").unwrap();
    let request = json!({"path":path,"options":{
        "printer_name":"PrintBridge CI",
        "paper":{"id":"9","name":"A4","width_mm":297.0,"height_mm":210.0},
        "copies":1
    }});
    // 不存在的打印机不能触发父进程预检，损坏的文件应由子进程先报告。
    let backend = print_bridge_runtime::printing::windows_backend(worker.clone());
    let options = serde_json::from_value(request["options"].clone()).unwrap();
    for expected in ["load pdfium.dll", "FPDF_LoadMemDocument64"] {
        let error = backend.print_pdf(&path, &options).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
        let mut child = Command::new(&worker)
            .arg("--print-worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(child.stdin.take().unwrap(), "{request}").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("worker did not exit");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{:?}", output.status);
        let event: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            event["Failed"].as_str().unwrap().contains(expected),
            "{event}"
        );
        if expected == "load pdfium.dll" {
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/windows/pdfium.dll"),
                dir.path().join("pdfium.dll"),
            )
            .unwrap();
        }
    }
}

/// 服务器名可能被 OpenPrinterW 接受，但不是已安装的打印队列。
#[test]
fn worker_rejects_server_names_as_missing_printers() {
    use print_bridge_runtime::{
        document::test_pages_to_pdf, printing::PrintError, protocol::EffectivePaper,
    };

    let dir = tempfile::tempdir().unwrap();
    let worker = dir.path().join("PrintBridge.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_print-bridge-desktop"), &worker).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/windows/pdfium.dll"),
        dir.path().join("pdfium.dll"),
    )
    .unwrap();
    let path = dir.path().join("valid.pdf");
    test_pages_to_pdf(
        &EffectivePaper {
            width_mm: 210.0,
            height_mm: 297.0,
        },
        "Printer A",
        false,
        &path,
    )
    .unwrap();
    let server = r"\\localhost";
    let options = serde_json::from_value(json!({
        "printer_name": server,
        "paper":{"id":"9","name":"A4","width_mm":210.0,"height_mm":297.0},
        "copies":1
    }))
    .unwrap();
    let backend = print_bridge_runtime::printing::windows_backend(worker);
    assert!(
        matches!(backend.print_pdf(&path, &options), Err(PrintError::PrinterNotFound(name)) if name == server)
    );
}
