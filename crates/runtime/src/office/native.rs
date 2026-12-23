//! 同一个 Agent 的原生 Office 任务串行复用子进程，超时后回收整个转换器。
use super::{OfficeConvertError, OFFICE_CONVERSION_TIMEOUT};
use crate::fonts;
use office2pdf::{
    config::{ConvertOptions, Format},
    error::ConvertWarning,
};
use print_bridge_cli::client::{read_frame, write_frame};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, Command},
    sync::Mutex,
};

const FLAG: &str = "--office-worker";
const CONVERTER: &str = "office2pdf";

#[derive(Default)]
pub(crate) struct NativeWorker(Mutex<Option<Child>>);

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(super) enum NativeError {
    MissingFormula,
    OmittedContent,
    Conversion,
}

type Report = Result<usize, NativeError>;

impl NativeWorker {
    /// 仅把任务暂存路径传给子进程，正常完成后保留已加载的字体。
    pub(super) async fn convert(
        &self,
        input: &Path,
        output: &Path,
    ) -> Result<&'static str, OfficeConvertError> {
        let mut slot = self.0.lock().await;
        if let Some(child) = slot.as_mut() {
            if child.try_wait()?.is_some() {
                *slot = None;
            }
        }
        let mut child = match slot.take() {
            Some(child) => child,
            None => {
                let mut command = Command::new(std::env::current_exe()?);
                #[cfg(windows)]
                command.creation_flags(0x08000000); // CREATE_NO_WINDOW
                command
                    .arg(FLAG)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()?
            }
        };
        let report = request(&mut child, input, OFFICE_CONVERSION_TIMEOUT).await?;
        *slot = Some(child);
        match report {
            Ok(count) => {
                if count > 0 {
                    log::warn!("office2pdf returned {count} layout or fallback warnings");
                }
                tokio::fs::rename(input.with_extension("pdf"), output).await?;
                Ok(CONVERTER)
            }
            Err(NativeError::MissingFormula) => Err(OfficeConvertError::MissingFormula),
            Err(NativeError::OmittedContent) => Err(OfficeConvertError::OmittedContent),
            Err(NativeError::Conversion) => Err(OfficeConvertError::CommandFailed {
                converter: CONVERTER,
                message: "native conversion failed".into(),
            }),
        }
    }
}

/// 超时或管道损坏时先终止并等待子进程退出，防止下个任务与它重叠。
async fn request(
    child: &mut Child,
    input: &Path,
    timeout: Duration,
) -> Result<Report, OfficeConvertError> {
    let exchange = async {
        let data = serde_json::to_vec(input)?;
        write_frame(child.stdin.as_mut().unwrap(), &data)
            .await
            .map_err(io::Error::other)?;
        let reply = read_frame(child.stdout.as_mut().unwrap())
            .await
            .map_err(io::Error::other)?;
        Ok::<Report, io::Error>(serde_json::from_slice(&reply)?)
    };
    let result = tokio::time::timeout(timeout, exchange).await;
    if !matches!(result, Ok(Ok(_))) {
        child.kill().await?;
    }
    result
        .map_err(|_| OfficeConvertError::TimedOut {
            converter: CONVERTER,
            seconds: timeout.as_secs(),
        })?
        .map_err(Into::into)
}

/// 在 GUI、CLI 和服务启动之前分流内部 Office 子进程。
pub fn run_office_worker_if_requested() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(FLAG)) {
        std::process::exit(i32::from(serve().is_err()));
    }
}

/// 每个进程只初始化一次字体，父进程关闭管道后退出。
#[tokio::main(flavor = "current_thread")]
async fn serve() -> io::Result<()> {
    let mut input = tokio::io::stdin();
    let mut output = tokio::io::stdout();
    let options = ConvertOptions {
        font_bytes: vec![
            fonts::SANS.to_vec(),
            fonts::SANS_BOLD.to_vec(),
            fonts::SERIF.to_vec(),
        ],
        last_resort_font_family: Some("Noto Sans SC".to_owned()),
        ..Default::default()
    };
    while let Ok(frame) = read_frame(&mut input).await {
        let path: std::path::PathBuf = serde_json::from_slice(&frame)?;
        let reply = convert_file(&path, &options);
        write_frame(&mut output, &serde_json::to_vec(&reply)?)
            .await
            .map_err(io::Error::other)?;
        output.flush().await?;
    }
    Ok(())
}

/// 只有完整转换的 PDF 才能离开隔离目录。
fn convert_file(path: &Path, options: &ConvertOptions) -> Report {
    let format = path
        .extension()
        .and_then(|s| s.to_str())
        .and_then(Format::from_extension)
        .ok_or(NativeError::Conversion)?;
    let data = fs::read(path).map_err(|_| NativeError::Conversion)?;
    if format == Format::Xlsx {
        super::xlsx::check_formula_cache(&data)?;
    }
    let result =
        office2pdf::convert_bytes(&data, format, options).map_err(|_| NativeError::Conversion)?;
    if result.warnings.iter().any(omits_content) {
        return Err(NativeError::OmittedContent);
    }
    fs::File::create_new(path.with_extension("pdf"))
        .and_then(|mut file| file.write_all(&result.pdf))
        .map_err(|_| NativeError::Conversion)?;
    Ok(result.warnings.len())
}

/// 0.12.1 将两种仅影响段落对齐的降级也归类为 ParseSkipped。
fn omits_content(warning: &ConvertWarning) -> bool {
    match warning {
        ConvertWarning::UnsupportedElement { .. } => true,
        ConvertWarning::ParseSkipped { format, reason } => {
            !(format == "DOCX"
                && (reason.starts_with("Section vertical justification is unsupported;")
                    || reason.starts_with("Mixed continuous section alignment is approximate ")))
        }
        ConvertWarning::PartialElement { .. } | ConvertWarning::FallbackUsed { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_elements_stop_printing_but_layout_warnings_do_not() {
        assert!(omits_content(&ConvertWarning::UnsupportedElement {
            format: "PPTX".into(),
            element: "slide 1 image omitted".into()
        }));
        assert!(omits_content(&ConvertWarning::ParseSkipped {
            format: "PPTX".into(),
            reason: "slide 2 failed to parse".into()
        }));
        assert!(!omits_content(&ConvertWarning::ParseSkipped {
            format: "DOCX".into(),
            reason: "Section vertical justification is unsupported; rendering at the top".into()
        }));
        assert!(!omits_content(&ConvertWarning::PartialElement {
            format: "DOCX".into(),
            element: "layout".into(),
            detail: "approximate".into()
        }));
        assert!(!omits_content(&ConvertWarning::FallbackUsed {
            format: "DOCX".into(),
            from: "Arial".into(),
            to: "Noto Sans SC".into()
        }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_reaps_the_worker_before_returning() {
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let error = request(
            &mut child,
            Path::new("test.docx"),
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, OfficeConvertError::TimedOut { .. }));
        assert!(child.try_wait().unwrap().is_some());
    }
}
