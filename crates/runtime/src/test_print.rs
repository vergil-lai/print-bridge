use crate::{
    config::AgentConfig,
    document::{test_pages_to_pdf, DocumentError},
    printing::{PrintError, PrintOptions},
    queue::paper_info_from_effective,
    state::AgentState,
};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// 测试打印校准页时可能返回的错误。
#[derive(Debug, Error)]
pub enum TestPrintError {
    #[error("printer not configured")]
    PrinterNotConfigured,
    #[error("paper not configured")]
    PaperNotConfigured,
    #[error("document generation failed: {0}")]
    Document(#[from] DocumentError),
    #[error("print failed: {0}")]
    Print(#[from] PrintError),
}

/// 使用当前默认打印设置提交测试页。
pub async fn print_calibration_page(
    state: &AgentState,
    continuous: bool,
) -> Result<(), TestPrintError> {
    let config = state.config.read().await.clone();
    print_calibration_page_with_config(state, config, continuous).await
}

/// 使用指定配置生成并提交一张标签校准页，不持久化配置。
pub async fn print_calibration_page_with_config(
    state: &AgentState,
    config: AgentConfig,
    continuous: bool,
) -> Result<(), TestPrintError> {
    let path = calibration_temp_path();
    let result = print_calibration_page_inner(state, &config, &path, continuous).await;
    let _ = std::fs::remove_file(&path);

    result
}

/// 使用传入的设置快照打印校准页，允许测试尚未保存的渲染选项。
async fn print_calibration_page_inner(
    state: &AgentState,
    config: &AgentConfig,
    path: &Path,
    continuous: bool,
) -> Result<(), TestPrintError> {
    let printer_name = config
        .printing
        .default_printer
        .as_ref()
        .ok_or(TestPrintError::PrinterNotConfigured)?;
    let paper = config
        .printing
        .default_paper
        .as_ref()
        .ok_or(TestPrintError::PaperNotConfigured)?;
    test_pages_to_pdf(paper, printer_name, continuous, path)?;

    let options = PrintOptions {
        alignment_test: continuous,
        duplex: Default::default(),
        color_mode: Default::default(),
        #[cfg(windows)]
        render_mode: config.printing.render_mode(printer_name),
        printer_name: printer_name.clone(),
        paper: paper_info_from_effective(paper),
        copies: 1,
    };
    crate::queue::submit_pdf(state, path, &options).await?;

    Ok(())
}

/// 为每次校准生成独立的临时路径。
fn calibration_temp_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "print-bridge-calibration-{}.pdf",
        uuid::Uuid::now_v7()
    ))
}
