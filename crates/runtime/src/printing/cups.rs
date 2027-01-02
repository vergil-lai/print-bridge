use super::{
    common_label_papers, cups_media_option, paper_name, resolve_paper_for_print,
    submitted_at_rfc3339, PaperInfo, PrintBackend, PrintError, PrintOptions, PrintResult,
    PrintSubmission, PrinterInfo, PrinterMediaTypeInfo, PrinterTrayInfo, RawPrintOptions,
};
use print_bridge_core::printing::{ColorMode, Duplex};
use print_bridge_core::tracking::{Probe, SubmitContext};
use std::{collections::HashMap, io::Write, path::Path, process::Command};

/// 基于 CUPS 命令行工具的打印后端。
#[derive(Debug, Clone, Copy)]
pub struct CupsPrintBackend {
    platform: CupsPlatform,
}

/// CUPS 后端当前运行的平台差异。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CupsPlatform {
    #[cfg(any(target_os = "macos", test))]
    Macos,
    #[cfg(any(target_os = "linux", test))]
    Linux,
}

impl CupsPrintBackend {
    /// 创建 macOS CUPS 打印后端。
    #[cfg(any(target_os = "macos", test))]
    pub fn macos() -> Self {
        Self {
            platform: CupsPlatform::Macos,
        }
    }

    /// 创建 Linux CUPS 打印后端。
    #[cfg(any(target_os = "linux", test))]
    pub fn linux() -> Self {
        Self {
            platform: CupsPlatform::Linux,
        }
    }

    fn backend_name(self) -> &'static str {
        match self.platform {
            #[cfg(any(target_os = "macos", test))]
            CupsPlatform::Macos => "macos-cups",
            #[cfg(any(target_os = "linux", test))]
            CupsPlatform::Linux => "linux-cups",
        }
    }

    fn raw_backend_name(self) -> &'static str {
        match self.platform {
            #[cfg(any(target_os = "macos", test))]
            CupsPlatform::Macos => "macos-cups-raw",
            #[cfg(any(target_os = "linux", test))]
            CupsPlatform::Linux => "linux-cups-raw",
        }
    }
}

impl PrintBackend for CupsPrintBackend {
    /// 包含发现的目标，并保留系统默认打印机。
    fn settings_printers(&self) -> super::QueueQuery<PrintResult<Vec<PrinterInfo>>> {
        Box::pin(async {
            let (names, default) = tokio::join!(heartbeat_lpstat("-e"), heartbeat_lpstat("-d"));
            Ok(parse_lpstat_destinations(
                &names?,
                default
                    .ok()
                    .and_then(|v| parse_default_destination(&v))
                    .as_deref(),
                &HashMap::new(),
            ))
        })
    }

    /// 超时取消时由 Tokio 终止 lpstat 或 lpoptions。
    fn settings_papers(&self, name: String) -> super::QueueQuery<PrintResult<Vec<PaperInfo>>> {
        Box::pin(async move {
            let options = query_options(&name).await?;
            if !options.status.success() {
                return Err(PrintError::PrinterNotFound(name));
            }
            Ok(available_papers(&String::from_utf8_lossy(&options.stdout)))
        })
    }

    /// lpstat -e 与设置页一致，也包含已发现但没有固定端口的目标。
    fn profile_queues(&self) -> super::QueueQuery<PrintResult<Vec<PrinterInfo>>> {
        Box::pin(async {
            let output = heartbeat_lpstat("-e").await?;
            Ok(parse_lpstat_destinations(&output, None, &HashMap::new()))
        })
    }
    fn check_profile(&self, options: PrintOptions) -> super::QueueQuery<PrintResult<()>> {
        Box::pin(async move { checked_media(&options).await.map(|_| ()) })
    }
    /// 详情和入队预检共享可取消的能力查询。
    fn duplex_modes(
        &self,
        name: String,
        paper: Option<PaperInfo>,
    ) -> super::QueueQuery<PrintResult<Option<Vec<Duplex>>>> {
        Box::pin(async move {
            let output = driver_options(&name).await?;
            checked_duplex(&name, paper, &String::from_utf8_lossy(&output))
                .await
                .map(|(modes, _)| modes)
        })
    }

    /// Read the configured CUPS queue state.
    fn observe_queue(
        &self,
        queue: String,
    ) -> super::QueueQuery<Option<print_bridge_core::tracking::PrinterSnapshot>> {
        Box::pin(super::isolated_queue_snapshot(queue))
    }

    /// Enumerate configured queues only, without DPI or paper queries.
    fn list_queues(&self) -> super::QueueQuery<PrintResult<Vec<PrinterInfo>>> {
        Box::pin(async {
            let (output, default) = tokio::join!(heartbeat_lpstat("-v"), heartbeat_lpstat("-d"));
            let output = output?;
            let ports = parse_lpstat_devices(&output);
            if ports.len() != output.lines().filter(|l| !l.trim().is_empty()).count() {
                return Err(command_error("lpstat", "unrecognized queue list".into()));
            }
            let mut names = ports.keys().cloned().collect::<Vec<_>>();
            names.sort();
            Ok(parse_lpstat_destinations(
                &names.join("\n"),
                default
                    .ok()
                    .and_then(|v| parse_default_destination(&v))
                    .as_deref(),
                &ports,
            ))
        })
    }

    /// Read full print settings for local clients.
    fn list_printers(&self) -> PrintResult<Vec<PrinterInfo>> {
        let printers_output = run_command("lpstat", &["-e"])?;
        let default_printer = current_default_printer();
        let ports = current_printer_ports();

        let mut printers =
            parse_lpstat_destinations(&printers_output, default_printer.as_deref(), &ports);
        for printer in &mut printers {
            printer.dpi = read_lpoptions(&printer.name)
                .ok()
                .and_then(|output| parse_lpoptions_dpi(&output));
        }

        Ok(printers)
    }

    /// 列出 CUPS 纸张选项；不可用时回退到常见标签纸尺寸。
    fn list_papers(&self, printer_name: &str) -> PrintResult<Vec<PaperInfo>> {
        ensure_printer_exists(printer_name)?;

        let output = read_lpoptions(printer_name)?;

        Ok(available_papers(&output))
    }

    /// 列出 CUPS 纸盒或进纸来源选项。
    fn list_trays(&self, printer_name: &str) -> PrintResult<Vec<PrinterTrayInfo>> {
        ensure_printer_exists(printer_name)?;
        read_lpoptions(printer_name).map(|output| parse_lpoptions_trays(&output))
    }

    /// 列出 CUPS 介质类型选项。
    fn list_media_types(&self, printer_name: &str) -> PrintResult<Vec<PrinterMediaTypeInfo>> {
        ensure_printer_exists(printer_name)?;
        read_lpoptions(printer_name).map(|output| parse_lpoptions_media_types(&output))
    }

    /// 使用明确的份数和介质设置把 PDF 发送给 CUPS。
    fn print_pdf(&self, path: &Path, options: &PrintOptions) -> PrintResult<PrintSubmission> {
        self.submit_pdf(
            path,
            options,
            &SubmitContext {
                attempt_id: "calibration",
                started: &|_| {},
            },
        )
    }
    fn submit_pdf(
        &self,
        path: &Path,
        options: &PrintOptions,
        ctx: &SubmitContext<'_>,
    ) -> PrintResult<PrintSubmission> {
        let (token, color) = if options.profile.is_some() || options.duplex.is_double_sided() {
            timed_query(checked_media(options)).ok_or_else(|| {
                if options.duplex.is_double_sided() {
                    PrintError::DuplexNotSupported
                } else if options.color_mode != ColorMode::Default {
                    PrintError::ColorModeNotSupported
                } else {
                    command_error("lpoptions", "profile check timed out".into())
                }
            })??
        } else {
            ensure_printer_exists(&options.printer_name)?;
            let output = read_lpoptions(&options.printer_name)?;
            let media = cups_media_option(&resolve_paper_for_print(
                &available_papers(&output),
                &options.paper,
            ));
            let mut color = color_option(&output, options.color_mode)?;
            if color.is_none() && options.color_mode != ColorMode::Default {
                color = Some(
                    timed_query(confirmed_color(options))
                        .ok_or(PrintError::ColorModeNotSupported)??,
                );
            }
            (media, color)
        };
        let copies = options.copies.max(1).to_string();
        let media = format!("media={token}");
        let mut args = pdf_args(
            &copies,
            &media,
            options.duplex,
            options.alignment_test,
            color.as_deref(),
        );
        if let Some(profile) = options.profile.as_deref() {
            profile_args(&mut args, profile);
        }
        run_lp(&options.printer_name, &args, path, self.backend_name(), ctx)
    }

    /// 使用 CUPS raw 模式把原始打印指令提交给打印机。
    fn print_raw(&self, data: &[u8], options: &RawPrintOptions) -> PrintResult<PrintSubmission> {
        self.submit_raw(
            data,
            options,
            &SubmitContext {
                attempt_id: "raw",
                started: &|_| {},
            },
        )
    }
    fn submit_raw(
        &self,
        data: &[u8],
        options: &RawPrintOptions,
        ctx: &SubmitContext<'_>,
    ) -> PrintResult<PrintSubmission> {
        ensure_printer_exists(&options.printer_name)?;
        let path = temp_raw_path();
        write_raw_temp_file(&path, data)?;

        let result = run_lp(
            &options.printer_name,
            &["-o", "raw"],
            &path,
            self.raw_backend_name(),
            ctx,
        );
        let _ = std::fs::remove_file(&path);
        result
    }

    fn backend_id(&self, raw: bool) -> &'static str {
        if raw {
            self.raw_backend_name()
        } else {
            self.backend_name()
        }
    }
    fn observe_job(&self, queue: &str, id: &str, attempt: &str) -> Probe {
        super::cups_query::job(queue, id, attempt)
    }
}

/// IPP 关键字与 PPD 选项值不可混用，优先保留连续灰度。
fn ipp_color_choices(mode: ColorMode) -> &'static [&'static str] {
    match mode {
        ColorMode::Default => &[],
        ColorMode::Color => &["color"],
        ColorMode::Monochrome => &[
            "monochrome",
            "process-monochrome",
            "bi-level",
            "process-bi-level",
        ],
    }
}

/// 仅使用驱动声明的值。未列出色彩选项时由调用方查询队列的 IPP 能力。
fn color_option(output: &str, mode: ColorMode) -> PrintResult<Option<String>> {
    if mode == ColorMode::Default {
        return Ok(None);
    }
    let mono = mode == ColorMode::Monochrome;
    let switches: &[(&str, &[&str])] = &[
        ("print-color-mode", ipp_color_choices(mode)),
        ("HPColorAsGray", if mono { &["True"] } else { &["False"] }),
        (
            "HPColorMode",
            if mono {
                &["grayscale", "true-black"]
            } else {
                &["colorsmart", "colorsync", "AdobeRGB"]
            },
        ),
        (
            "ColorModel",
            if mono {
                &["Gray", "DeviceGray", "FastGray"]
            } else {
                &[
                    "RGB",
                    "sRGB",
                    "AdobeRGB",
                    "DeviceRGB",
                    "CMYK",
                    "DeviceCMYK",
                    "RGBW",
                    "Color",
                    "CMY",
                ]
            },
        ),
    ];
    for &(key, ids) in switches {
        let Some(line) = output.lines().find(|line| {
            line.split(['/', ':'])
                .next()
                .is_some_and(|id| id.eq_ignore_ascii_case(key))
        }) else {
            continue;
        };
        let choices = parse_option_choices(line);
        if let Some(choice) = ids
            .iter()
            .find_map(|id| choices.iter().find(|c| c.id.eq_ignore_ascii_case(id)))
        {
            return Ok(Some(format!("{key}={}", choice.id)));
        }
        // 有些 HP 驱动只在 HPColorMode 中列出色彩管理方式，仍需检查 ColorModel。
        if key != "HPColorMode" {
            return Err(PrintError::ColorModeNotSupported);
        }
    }
    Ok(None)
}

/// 不能确认显式色彩要求时，在创建打印任务前拒绝送印。
fn ipp_color_option(modes: &[String], mode: ColorMode) -> PrintResult<String> {
    ipp_color_choices(mode)
        .iter()
        .find(|id| modes.iter().any(|v| v == **id))
        .map(|id| format!("print-color-mode={id}"))
        .ok_or(PrintError::ColorModeNotSupported)
}

/// 未指定单双面时保留队列默认值，定位测试始终单面、原尺寸输出。
fn pdf_args<'a>(
    copies: &'a str,
    media: &'a str,
    duplex: Duplex,
    alignment_test: bool,
    color: Option<&'a str>,
) -> Vec<&'a str> {
    let mut args = vec!["-n", copies, "-o", media];
    if color.is_some() || (!alignment_test && duplex.is_double_sided()) {
        args.extend(["-o", "ipp-attribute-fidelity=true"]);
    }
    if let Some(color) = color {
        args.extend(["-o", color]);
    }
    if alignment_test {
        args.extend(["-o", "sides=one-sided", "-o", "print-scaling=none"]);
    } else {
        match duplex {
            Duplex::Default => {}
            Duplex::Simplex => args.extend(["-o", "sides=one-sided"]),
            Duplex::LongEdge => args.extend(["-o", "sides=two-sided-long-edge"]),
            Duplex::ShortEdge => args.extend(["-o", "sides=two-sided-short-edge"]),
        }
    }
    args
}

/// Both file and RAW use the same receipt rules. A child lost after spawn may have submitted.
fn run_lp(
    printer: &str,
    args: &[&str],
    path: &Path,
    backend: &str,
    ctx: &SubmitContext<'_>,
) -> PrintResult<PrintSubmission> {
    let child = Command::new("lp")
        .env("LC_ALL", "C")
        .arg("-t")
        .arg(format!("PrintBridge-{}", ctx.attempt_id))
        .arg("-d")
        .arg(printer)
        .args(args)
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| command_error("lp", e.to_string()))?;
    let output = child
        .wait_with_output()
        .map_err(|e| PrintError::Uncertain {
            system_job_id: None,
            stage: "cups_receipt",
            reason: e.to_string(),
        })?;
    lp_receipt(output, backend, ctx)
}

fn lp_receipt(
    output: std::process::Output,
    backend: &str,
    ctx: &SubmitContext<'_>,
) -> PrintResult<PrintSubmission> {
    let system_job_id = parse_lp_job_id(&String::from_utf8_lossy(&output.stdout));
    if let Some(id) = &system_job_id {
        (ctx.started)(id.clone());
    }
    if !output.status.success() {
        // lp may have created and sent the job before losing the scheduler's final reply.
        return Err(PrintError::Uncertain {
            system_job_id,
            stage: "cups_receipt",
            reason: "lp did not confirm submission".into(),
        });
    }
    Ok(PrintSubmission {
        submitted_at: submitted_at_rfc3339(),
        backend: backend.into(),
        tracking_supported: system_job_id.is_some(),
        system_job_id,
    })
}

fn temp_raw_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("print-bridge-raw-{}.bin", uuid::Uuid::now_v7()))
}

fn write_raw_temp_file(path: &Path, data: &[u8]) -> PrintResult<()> {
    let mut file = std::fs::File::create(path)
        .map_err(|error| command_error("raw-temp-file", error.to_string()))?;
    file.write_all(data)
        .map_err(|error| command_error("raw-temp-file", error.to_string()))?;
    file.flush()
        .map_err(|error| command_error("raw-temp-file", error.to_string()))
}

fn parse_lp_job_id(output: &str) -> Option<String> {
    output
        .split_once("request id is ")
        .and_then(|(_, request)| request.split_whitespace().next())
        .map(|part| part.trim_end_matches('.').to_string())
}

/// 把 `lpstat -e` 输出解析为打印机摘要。
fn parse_lpstat_destinations(
    output: &str,
    default_printer: Option<&str>,
    ports: &HashMap<String, String>,
) -> Vec<PrinterInfo> {
    output
        .lines()
        .filter_map(|line| {
            let name = line.trim();
            if name.is_empty() {
                return None;
            }

            let mut printer = PrinterInfo::new(name.to_string(), default_printer == Some(name));
            if let Some(port) = ports.get(name) {
                let (is_local, is_network, is_virtual) = classify_port(port);
                printer.port = Some(port.clone());
                printer.is_local = is_local;
                printer.is_network = is_network;
                printer.is_virtual = is_virtual;
            }

            Some(printer)
        })
        .collect()
}

/// Unlike interactive print commands, inventory must be cancellable on every tick.
async fn heartbeat_lpstat(flag: &str) -> PrintResult<String> {
    let output = tokio::process::Command::new("lpstat")
        .env("LC_ALL", "C")
        .arg(flag)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| command_error("lpstat", e.to_string()))?;
    if !output.status.success() {
        return Err(command_error("lpstat", "queue enumeration failed".into()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// 读取当前默认 CUPS 目标。
fn current_default_printer() -> Option<String> {
    run_command("lpstat", &["-d"])
        .ok()
        .and_then(|output| parse_default_destination(&output))
}

/// 读取 CUPS 目标和设备 URI 的映射。
fn current_printer_ports() -> HashMap<String, String> {
    run_command("lpstat", &["-v"])
        .ok()
        .map(|output| parse_lpstat_devices(&output))
        .unwrap_or_default()
}

/// 解析 `lpstat -v` 输出中的设备 URI。
fn parse_lpstat_devices(output: &str) -> HashMap<String, String> {
    output
        .lines()
        .filter_map(|line| {
            let (prefix, port) = line.split_once(": ")?;
            let name = prefix.strip_prefix("device for ").unwrap_or(prefix).trim();
            if name.is_empty() || port.trim().is_empty() {
                None
            } else {
                Some((name.to_string(), port.trim().to_string()))
            }
        })
        .collect()
}

/// 根据 CUPS 设备 URI 做保守的本地/网络/虚拟分类。
fn classify_port(port: &str) -> (Option<bool>, Option<bool>, Option<bool>) {
    let lower = port.to_ascii_lowercase();
    let is_virtual = lower.starts_with("file:") || lower.contains("pdf") || lower.contains("fax");
    let is_network = lower.starts_with("ipp:")
        || lower.starts_with("ipps:")
        || lower.starts_with("http:")
        || lower.starts_with("https:")
        || lower.starts_with("socket:")
        || lower.starts_with("lpd:")
        || lower.starts_with("smb:")
        || lower.starts_with("dnssd:");
    let is_local =
        lower.starts_with("usb:") || lower.starts_with("serial:") || lower.starts_with("parallel:");

    if is_virtual {
        (Some(false), Some(false), Some(true))
    } else if is_network {
        (Some(false), Some(true), Some(false))
    } else if is_local {
        (Some(true), Some(false), Some(false))
    } else {
        (None, None, None)
    }
}

/// 解析本地化或英文的 `lpstat -d` 输出。
fn parse_default_destination(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (_, destination) = line.rsplit_once(':').or_else(|| line.rsplit_once('：'))?;
        let destination = destination.trim();
        if destination.is_empty() {
            None
        } else {
            Some(destination.to_string())
        }
    })
}

/// CUPS 选项可以省略斜杠后的本地化说明。
fn paper_tokens(output: &str) -> impl Iterator<Item = &str> {
    output
        .lines()
        .filter_map(|line| {
            let (option, choices) = line.split_once(':')?;
            let key = option.split('/').next()?.trim();
            (key.eq_ignore_ascii_case("pagesize") || key.eq_ignore_ascii_case("media"))
                .then_some(choices)
        })
        .flat_map(str::split_whitespace)
        .map(|s| s.trim_start_matches('*'))
}

/// 自定义尺寸上下限不属于可选纸型。
fn parse_lpoptions_papers(output: &str) -> Vec<PaperInfo> {
    paper_tokens(output)
        .filter_map(parse_paper_choice)
        .collect()
}

/// 从 `lpoptions -l` 输出中提取纸盒或进纸来源。
fn parse_lpoptions_trays(output: &str) -> Vec<PrinterTrayInfo> {
    output
        .lines()
        .filter(|line| option_starts_with(line, &["inputslot/", "mediasource/"]))
        .flat_map(|line| parse_option_choices(line).into_iter())
        .map(|choice| PrinterTrayInfo {
            id: choice.id,
            name: choice.name,
        })
        .collect()
}

/// 从 `lpoptions -l` 输出中提取介质类型。
fn parse_lpoptions_media_types(output: &str) -> Vec<PrinterMediaTypeInfo> {
    output
        .lines()
        .filter(|line| option_starts_with(line, &["mediatype/", "mediaclass/"]))
        .flat_map(|line| parse_option_choices(line).into_iter())
        .map(|choice| PrinterMediaTypeInfo {
            id: choice.id,
            name: choice.name,
        })
        .collect()
}

/// 从 `lpoptions -l` 输出中提取当前或最高 DPI。
fn parse_lpoptions_dpi(output: &str) -> Option<u32> {
    output
        .lines()
        .filter(|line| option_starts_with(line, &["resolution/", "printerresolution/"]))
        .flat_map(parse_option_choices)
        .filter_map(|choice| parse_dpi_choice(&choice.id))
        .max()
}

fn option_starts_with(line: &str, prefixes: &[&str]) -> bool {
    let option = line.to_ascii_lowercase();
    prefixes.iter().any(|prefix| option.starts_with(prefix))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OptionChoice {
    id: String,
    name: String,
}

/// 把一行 CUPS/PPD 选项解析为通用 choices。
fn parse_option_choices(line: &str) -> Vec<OptionChoice> {
    let Some((_, choices)) = line.split_once(':') else {
        return Vec::new();
    };

    choices
        .split_whitespace()
        .filter_map(|choice| parse_option_choice(choice.trim_start_matches('*')))
        .collect()
}

fn parse_option_choice(choice: &str) -> Option<OptionChoice> {
    if choice.is_empty() {
        return None;
    }

    let (id, name) = choice.split_once('/').unwrap_or((choice, choice));

    Some(OptionChoice {
        id: id.to_string(),
        name: name.replace('_', " "),
    })
}

fn parse_dpi_choice(choice: &str) -> Option<u32> {
    let lower = choice.to_ascii_lowercase();
    let dpi_index = lower.find("dpi").unwrap_or(lower.len());
    lower[..dpi_index]
        .split(|character: char| !character.is_ascii_digit())
        .filter_map(|part| part.parse::<u32>().ok())
        .max()
}

/// 把一个 CUPS 介质 token 解析为毫米纸张尺寸。
fn parse_paper_choice(choice: &str) -> Option<PaperInfo> {
    let token = choice.to_ascii_lowercase();
    if token.starts_with("custom_min_") || token.starts_with("custom_max_") {
        return None;
    }
    if let Some((name, width_mm, height_mm)) = known_paper_size(choice) {
        return Some(PaperInfo {
            id: choice.to_string(),
            name: name.to_string(),
            width_mm,
            height_mm,
        });
    }

    let size = choice
        .strip_prefix("Custom.")
        .or_else(|| choice.strip_prefix("custom_"))
        .unwrap_or(choice);
    let (width_mm, height_mm) = parse_dimension_pair(size)?;

    Some(PaperInfo {
        id: choice.to_string(),
        name: paper_name(width_mm, height_mm),
        width_mm,
        height_mm,
    })
}

/// 识别 CUPS/PPD 中常见的命名纸张 token。
fn known_paper_size(choice: &str) -> Option<(&'static str, f64, f64)> {
    let token = normalized_media_token(choice);
    if media_token_has_part(&token, "a3") || media_token_has_part(&token, "a3jis") {
        Some(("A3", 297.0, 420.0))
    } else if media_token_has_part(&token, "a4") || media_token_has_part(&token, "a4jis") {
        Some(("A4", 210.0, 297.0))
    } else if media_token_has_part(&token, "a5") || media_token_has_part(&token, "a5jis") {
        Some(("A5", 148.0, 210.0))
    } else if media_token_has_part(&token, "a6") || media_token_has_part(&token, "a6jis") {
        Some(("A6", 105.0, 148.0))
    } else if media_token_has_part(&token, "b4jis") {
        Some(("B4", 257.0, 364.0))
    } else if media_token_has_part(&token, "b5jis") {
        Some(("B5", 182.0, 257.0))
    } else if media_token_has_part(&token, "b6jis") {
        Some(("B6", 128.0, 182.0))
    } else if media_token_has_part(&token, "letter") {
        Some(("Letter", 215.9, 279.4))
    } else if media_token_has_part(&token, "legal") {
        Some(("Legal", 215.9, 355.6))
    } else if media_token_has_part(&token, "tabloid") {
        Some(("Tabloid", 279.4, 431.8))
    } else if media_token_has_part(&token, "ledger") {
        Some(("Ledger", 431.8, 279.4))
    } else if media_token_has_part(&token, "executive") {
        Some(("Executive", 184.15, 266.7))
    } else {
        None
    }
}

fn normalized_media_token(choice: &str) -> String {
    choice
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

fn media_token_has_part(token: &str, part: &str) -> bool {
    token.split('_').any(|item| item == part)
}

/// 解析 `Custom.60x40mm`、`iso_a4_210x297mm` 或 `8.5x11` 这类尺寸 token。
fn parse_dimension_pair(size: &str) -> Option<(f64, f64)> {
    let normalized_size = size.replace("mmx", "x");
    let (size_without_unit, unit) = strip_unit_suffix(&normalized_size);
    let x_index = size_without_unit.rfind('x')?;
    let width = trailing_number(&size_without_unit[..x_index])?;
    let height = leading_number(&size_without_unit[x_index + 1..])?;
    let use_inches = unit == Some("in") || (unit.is_none() && width <= 20.0 && height <= 20.0);

    if use_inches {
        Some((round_mm(width * 25.4), round_mm(height * 25.4)))
    } else {
        Some((round_mm(width), round_mm(height)))
    }
}

fn round_mm(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn strip_unit_suffix(size: &str) -> (&str, Option<&'static str>) {
    let lower_size = size.to_ascii_lowercase();
    if lower_size.ends_with("mm") {
        (&size[..size.len() - 2], Some("mm"))
    } else if lower_size.ends_with("in") {
        (&size[..size.len() - 2], Some("in"))
    } else {
        (size, None)
    }
}

fn trailing_number(value: &str) -> Option<f64> {
    let start = value
        .char_indices()
        .rev()
        .find(|(_, character)| !character.is_ascii_digit() && *character != '.')
        .map(|(index, character)| index + character.len_utf8())
        .unwrap_or(0);

    value[start..].parse().ok()
}

fn leading_number(value: &str) -> Option<f64> {
    let end = value
        .char_indices()
        .find(|(_, character)| !character.is_ascii_digit() && *character != '.')
        .map(|(index, _)| index)
        .unwrap_or(value.len());

    value[..end].parse().ok()
}

/// 在查询纸张或打印前确保打印机名称存在。
fn ensure_printer_exists(printer_name: &str) -> PrintResult<()> {
    if run_command("lpstat", &["-e"])?
        .lines()
        .any(|name| !name.trim().is_empty() && name.trim() == printer_name)
    {
        Ok(())
    } else {
        Err(PrintError::PrinterNotFound(printer_name.to_string()))
    }
}

/// 驱动未列出纸型时仍允许自定义标签尺寸。
fn available_papers(output: &str) -> Vec<PaperInfo> {
    let papers = parse_lpoptions_papers(output);
    if papers.is_empty() {
        common_label_papers()
    } else {
        papers
    }
}

/// 同步提交接口也在 lp 启动前限时复查。超时取消查询和子进程。
fn timed_query<T: Send>(query: impl std::future::Future<Output = T> + Send) -> Option<T> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?;
                runtime.block_on(async {
                    tokio::time::timeout(std::time::Duration::from_secs(2), query)
                        .await
                        .ok()
                })
            })
            .join()
            .ok()
            .flatten()
    })
}

/// 在队列未提供 PPD 色彩选项时读取 IPP 能力。
async fn confirmed_color(options: &PrintOptions) -> PrintResult<String> {
    let modes = super::isolated_query::<Vec<String>>("--color-worker", &options.printer_name)
        .await
        .ok_or(PrintError::ColorModeNotSupported)?;
    ipp_color_option(&modes, options.color_mode)
}

/// 优先使用驱动声明的纸型，其次检查自定义尺寸范围。未声明纸型的标签机仍可用。
fn check_profile_paper(output: &str, paper: &PaperInfo) -> PrintResult<String> {
    let choices = parse_lpoptions_papers(output);
    if let Some(found) = super::find_matching_paper(&choices, paper) {
        return Ok(found.id.clone());
    }
    let mut custom = choices.is_empty();
    for token in paper_tokens(output) {
        let token = token.to_ascii_lowercase();
        let outside = if let Some(min) = token.strip_prefix("custom_min_") {
            parse_dimension_pair(min)
                .is_some_and(|(w, h)| paper.width_mm < w || paper.height_mm < h)
        } else if let Some(max) = token.strip_prefix("custom_max_") {
            parse_dimension_pair(max)
                .is_some_and(|(w, h)| paper.width_mm > w || paper.height_mm > h)
        } else {
            custom |= matches!(token.as_str(), "custom" | "custom.widthxheight");
            continue;
        };
        if outside {
            return Err(PrintError::PaperNotFound(paper.name.clone()));
        }
        custom = true;
    }
    if !custom {
        return Err(PrintError::PaperNotFound(paper.name.clone()));
    }
    Ok(super::custom_media_option(paper.width_mm, paper.height_mm))
}

/// 方向只作用于内容，纸型匹配始终使用方案保存的物理尺寸。
fn profile_args(args: &mut Vec<&str>, p: &print_bridge_core::profiles::PrintProfile) {
    use print_bridge_core::profiles::{Orientation, Scale};
    if !args.contains(&"ipp-attribute-fidelity=true") {
        args.extend(["-o", "ipp-attribute-fidelity=true"]);
    }
    match p.orientation {
        Orientation::Auto => {}
        Orientation::Portrait => args.extend(["-o", "orientation-requested=3"]),
        Orientation::Landscape => args.extend(["-o", "orientation-requested=4"]),
    }
    args.extend([
        "-o",
        match p.scale {
            Scale::Actual => "print-scaling=none",
            Scale::Fit => "print-scaling=fit",
            Scale::Shrink => "print-scaling=auto-fit",
        },
    ]);
}

/// 预检与提交复用相同的介质、翻转和色彩检查。
async fn checked_media(options: &PrintOptions) -> PrintResult<(String, Option<String>)> {
    let name = &options.printer_name;
    let bytes = driver_options(name).await?;
    let output = String::from_utf8_lossy(&bytes);
    let paper = options
        .profile
        .as_ref()
        .map(|p| crate::queue::paper_info_from_effective(&p.paper))
        .unwrap_or_else(|| options.paper.clone());
    let profile_media = options
        .profile
        .as_ref()
        .map(|_| check_profile_paper(&output, &paper))
        .transpose()?;
    let media = if options.duplex.is_double_sided() {
        let (modes, media) = checked_duplex(name, Some(paper), &output).await?;
        media
            .filter(|_| modes.is_some_and(|m| m.contains(&options.duplex)))
            .ok_or(PrintError::DuplexNotSupported)?
    } else if let Some(media) = profile_media {
        media
    } else {
        cups_media_option(&resolve_paper_for_print(&available_papers(&output), &paper))
    };
    let mut color = color_option(&output, options.color_mode)?;
    if color.is_none() && options.color_mode != ColorMode::Default {
        color = Some(confirmed_color(options).await?);
    }
    Ok((media, color))
}

/// 纸张、单双面和色彩复用同一次 lpoptions 查询。
async fn driver_options(name: &str) -> PrintResult<Vec<u8>> {
    let output = query_options(name).await.map_err(|error| match error {
        PrintError::PrinterNotFound(_) => error,
        _ => PrintError::DuplexNotSupported,
    })?;
    Ok(if output.status.success() {
        output.stdout
    } else {
        Vec::new()
    })
}

/// 先验证队列名，再读取驱动选项。
async fn query_options(name: &str) -> PrintResult<std::process::Output> {
    let names = heartbeat_lpstat("-e").await?;
    if !names
        .lines()
        .any(|line| !line.trim().is_empty() && line.trim() == name)
    {
        return Err(PrintError::PrinterNotFound(name.to_owned()));
    }
    tokio::process::Command::new("lpoptions")
        .args(["-p", name, "-l"])
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| command_error("lpoptions", e.to_string()))
}

/// 先检查驱动选项和双面单元，再用相同的介质关键字查询队列和 IPP 设备。
async fn checked_duplex(
    name: &str,
    paper: Option<PaperInfo>,
    output: &str,
) -> PrintResult<(Option<Vec<Duplex>>, Option<String>)> {
    let Some(mut modes) = parse_duplex_modes(output) else {
        return Ok((None, None));
    };
    if modes.is_empty() {
        return Ok((Some(modes), None));
    }
    let mut paper = paper.map(|p| resolve_paper_for_print(&available_papers(output), &p));
    if let Some(p) = &mut paper {
        p.id = super::cups_query::media_keyword(p).ok_or(PrintError::DuplexNotSupported)?;
    }
    let media = paper.as_ref().map(|p| p.id.clone());
    let Some(confirmed) = super::isolated_duplex_modes(name.to_owned(), paper).await? else {
        return Ok((None, None));
    };
    modes.retain(|mode| confirmed.contains(mode));
    Ok((Some(modes), media))
}

/// 只匹配 PPD 选项标识或 IPP sides 值，不根据本地化名称猜测。
fn parse_duplex_modes(output: &str) -> Option<Vec<Duplex>> {
    let mut long = false;
    let mut short = false;
    let mut simplex = false;
    let mut has_ipp_modes = false;
    for line in output.to_ascii_lowercase().lines() {
        let Some((option, values)) = line.split_once(':') else {
            continue;
        };
        let key = option.split_once('/').map_or(option, |(key, _)| key);
        match key.trim() {
            "duplex" | "jclduplex" | "efduplex" | "efduplexing" | "kd03duplex" | "sides"
            | "sides-supported" => {
                // 同时列出 PPD 和 IPP 能力时，后者优先，不能按并集合并。
                if key.trim() == "sides-supported" {
                    (long, short, simplex) = (false, false, false);
                    has_ipp_modes = true;
                } else if has_ipp_modes {
                    continue;
                }
                for choice in parse_option_choices(line) {
                    match choice.id.as_str() {
                        "duplexnotumble" | "longedge" | "top" | "two-sided-long-edge" => {
                            long = true
                        }
                        "duplextumble" | "shortedge" | "bottom" | "two-sided-short-edge" => {
                            short = true
                        }
                        "none" | "simplex" | "one-sided" | "off" | "false" => simplex = true,
                        _ => {}
                    }
                }
            }
            "duplexer" | "duplexunit" | "optionduplex" | "optionduplexer" => {
                let installed = values
                    .split_whitespace()
                    .find_map(|s| s.strip_prefix('*'))
                    .and_then(parse_option_choice)?;
                match installed.id.as_str() {
                    "true" | "on" | "installed" | "enabled" | "yes" | "1" => {}
                    "false" | "off" | "notinstalled" | "disabled" | "no" | "0" | "none" => {
                        return Some(vec![])
                    }
                    _ => return None,
                }
            }
            _ => {}
        }
    }
    match (long, short) {
        (true, true) => Some(vec![Duplex::LongEdge, Duplex::ShortEdge]),
        (true, false) => Some(vec![Duplex::LongEdge]),
        (false, true) => Some(vec![Duplex::ShortEdge]),
        (false, false) => simplex.then(Vec::new),
    }
}

/// 为失败的平台命令构造 PrintError。
fn command_error(command: &str, message: String) -> PrintError {
    PrintError::CommandFailed {
        command: command.to_string(),
        message,
    }
}

/// 运行命令，并在命令成功退出时返回 stdout。
fn run_command(command: &str, args: &[&str]) -> PrintResult<String> {
    let output = Command::new(command)
        .env("LC_ALL", "C")
        .args(args)
        .output()
        .map_err(|error| command_error(command, error.to_string()))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(command_error(
            command,
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }
}

/// 读取指定打印机的 CUPS/PPD 选项。
fn read_lpoptions(printer_name: &str) -> PrintResult<String> {
    let output = Command::new("lpoptions")
        .args(["-p", printer_name, "-l"])
        .output()
        .map_err(|error| command_error("lpoptions", error.to_string()))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(PrintError::PrinterNotFound(printer_name.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_port, parse_default_destination, parse_lp_job_id, parse_lpoptions_dpi,
        parse_lpoptions_media_types, parse_lpoptions_papers, parse_lpoptions_trays,
        parse_lpstat_destinations, parse_lpstat_devices, CupsPrintBackend,
    };
    use std::collections::HashMap;

    #[test]
    fn profile_media_and_scaling_respect_driver_options() {
        let p = super::parse_paper_choice("Custom.60x40mm").unwrap();
        assert!(super::check_profile_paper("PageSize/Paper: *A4 Letter", &p).is_err());
        assert!(super::check_profile_paper("PageSize/Paper: *A4 Custom.WIDTHxHEIGHT", &p).is_ok());
        assert!(super::check_profile_paper("PageSize/Paper: *Custom.60x40mm", &p).is_ok());
        assert!(super::check_profile_paper("PageSize/Paper: *Custom.50x30mm", &p).is_err());
        assert!(super::check_profile_paper("PageSize: *A4 Letter", &p).is_err());
        let output = "media: *A4 custom_min_50x30mm custom_max_100x150mm";
        assert_eq!(parse_lpoptions_papers(output).len(), 1);
        for (size, token) in [
            ("210x297mm", "A4"),
            ("50x30mm", "Custom.50x30mm"),
            ("100x150mm", "Custom.100x150mm"),
        ] {
            let paper = super::parse_paper_choice(size).unwrap();
            assert_eq!(super::check_profile_paper(output, &paper).unwrap(), token);
        }
        for size in ["49x40mm", "60x29mm", "101x40mm", "60x151mm"] {
            assert!(
                super::check_profile_paper(output, &super::parse_paper_choice(size).unwrap())
                    .is_err()
            );
        }
        for (mode, arg) in [("actual", "none"), ("fit", "fit"), ("shrink", "auto-fit")] {
            let profile=serde_json::from_value(serde_json::json!({"id":"x","name":"x","printer_name":"Label","paper":{"width_mm":60,"height_mm":40},"orientation":"landscape","scale":mode})).unwrap();
            let mut args = vec![];
            super::profile_args(&mut args, &profile);
            assert!(args.contains(&"orientation-requested=4"));
            assert!(args.contains(&format!("print-scaling={arg}").as_str()));
        }
    }

    #[test]
    fn duplex_ipp_modes_take_precedence_over_generated_options() {
        let ppd = "Duplex/Binding: *None DuplexNoTumble DuplexTumble";
        let ipp = "sides-supported: one-sided two-sided-long-edge";
        for output in [format!("{ppd}\n{ipp}"), format!("{ipp}\n{ppd}")] {
            assert_eq!(
                super::parse_duplex_modes(&output),
                Some(vec![super::Duplex::LongEdge])
            );
        }
    }

    #[test]
    fn duplex_recognizes_legacy_cups_bindings() {
        use super::Duplex::{LongEdge, ShortEdge};
        for key in ["JCLDuplex", "EFDuplex", "EFDuplexing", "KD03Duplex"] {
            let line = format!("{key}/Binding: *None DuplexNoTumble DuplexTumble");
            assert_eq!(
                super::parse_duplex_modes(&line),
                Some(vec![LongEdge, ShortEdge])
            );
        }
        assert_eq!(
            super::parse_duplex_modes("Duplex/Binding: *False"),
            Some(vec![])
        );
    }

    #[test]
    fn duplex_requires_the_exact_edge_and_an_enabled_unit() {
        use super::{
            parse_duplex_modes,
            Duplex::{LongEdge, ShortEdge},
        };
        for (line, expected) in [
            (
                "Duplex/双面: *None DuplexTumble DuplexNoTumble",
                Some(vec![LongEdge, ShortEdge]),
            ),
            ("Duplex: *DuplexNoTumble/Long None", Some(vec![LongEdge])),
            (
                "sides/Binding: *one-sided two-sided-short-edge",
                Some(vec![ShortEdge]),
            ),
            (
                "Duplex/Duplex: *None DuplexTumble\nDuplexer/Unit: *False True",
                Some(vec![]),
            ),
            ("Duplex/Duplex: *None", Some(vec![])),
            ("PageSize/Duplex: *A4 DuplexNoTumble", None),
            ("Duplex/Duplex: *Unknown", None),
            ("", None),
        ] {
            assert_eq!(parse_duplex_modes(line), expected, "{line}");
        }
    }

    #[test]
    fn color_mode_uses_the_hp_switch_even_with_an_rgb_only_color_model() {
        use super::{color_option, ColorMode};
        let officejet =
            "ColorModel/Color Model: *RGB RGBW\nHPColorMode/Color: colorsmart colorsync *grayscale";
        let laserjet = "HPColorAsGray/Print Color as Gray: *True False";
        for (driver, mono, color) in [
            (officejet, "HPColorMode=grayscale", "HPColorMode=colorsmart"),
            (laserjet, "HPColorAsGray=True", "HPColorAsGray=False"),
        ] {
            assert_eq!(
                color_option(driver, ColorMode::Monochrome)
                    .unwrap()
                    .as_deref(),
                Some(mono)
            );
            assert_eq!(
                color_option(driver, ColorMode::Color).unwrap().as_deref(),
                Some(color)
            );
            assert_eq!(color_option(driver, ColorMode::Default).unwrap(), None);
        }
    }

    #[test]
    fn color_mode_distinguishes_ipp_keywords_from_ppd_choices() {
        use super::{color_option, ColorMode, PrintError};
        for (mode, id) in [
            (ColorMode::Monochrome, "FastGray"),
            (ColorMode::Monochrome, "DeviceGray"),
            (ColorMode::Color, "DeviceRGB"),
            (ColorMode::Color, "DeviceCMYK"),
        ] {
            assert_eq!(
                color_option(&format!("ColorModel: *{id}"), mode).unwrap(),
                Some(format!("ColorModel={id}"))
            );
        }
        for driver in ["ColorModel: *RGB Black", "print-color-mode: *auto gray"] {
            assert!(matches!(
                color_option(driver, ColorMode::Monochrome),
                Err(PrintError::ColorModeNotSupported)
            ));
        }
        assert_eq!(
            color_option("print-color-mode: *auto bi-level", ColorMode::Monochrome)
                .unwrap()
                .as_deref(),
            Some("print-color-mode=bi-level")
        );
        assert_eq!(
            color_option("PageSize: *A4", ColorMode::Color).unwrap(),
            None
        );
    }

    #[test]
    fn color_fallback_requires_a_confirmed_ipp_keyword() {
        use super::{ipp_color_option, ColorMode, PrintError};
        let mono = ["bi-level".into(), "monochrome".into()];
        assert_eq!(
            ipp_color_option(&mono, ColorMode::Monochrome).unwrap(),
            "print-color-mode=monochrome"
        );
        assert_eq!(
            ipp_color_option(&["color".into()], ColorMode::Color).unwrap(),
            "print-color-mode=color"
        );
        for modes in [&mono[..], &[], &["auto".into()]] {
            assert!(matches!(
                ipp_color_option(modes, ColorMode::Color),
                Err(PrintError::ColorModeNotSupported)
            ));
        }
    }

    #[test]
    fn color_mode_respects_driver_choices_and_combines_with_duplex() {
        use super::{color_option, pdf_args, ColorMode, Duplex, PrintError};
        let ppd = "ColorModel/颜色: *RGB/彩色 Gray/黑白";
        assert_eq!(color_option(ppd, ColorMode::Default).unwrap(), None);
        assert_eq!(
            color_option(ppd, ColorMode::Color).unwrap().as_deref(),
            Some("ColorModel=RGB")
        );
        let mono = color_option(ppd, ColorMode::Monochrome).unwrap();
        assert_eq!(
            pdf_args("2", "media=A4", Duplex::LongEdge, false, mono.as_deref()),
            [
                "-n",
                "2",
                "-o",
                "media=A4",
                "-o",
                "ipp-attribute-fidelity=true",
                "-o",
                "ColorModel=Gray",
                "-o",
                "sides=two-sided-long-edge"
            ]
        );
        assert_eq!(color_option("", ColorMode::Monochrome).unwrap(), None);
        assert_eq!(
            color_option("print-color-mode: *auto color", ColorMode::Color)
                .unwrap()
                .as_deref(),
            Some("print-color-mode=color")
        );
        assert!(matches!(
            color_option("ColorModel/颜色: *Gray", ColorMode::Color),
            Err(PrintError::ColorModeNotSupported)
        ));
    }

    #[test]
    fn duplex_overrides_queue_defaults_only_when_requested() {
        use super::Duplex;
        assert_eq!(
            super::pdf_args("2", "media=A4", Duplex::Default, false, None),
            ["-n", "2", "-o", "media=A4"]
        );
        assert_eq!(
            super::pdf_args("2", "media=A4", Duplex::Simplex, false, None),
            ["-n", "2", "-o", "media=A4", "-o", "sides=one-sided"]
        );
        for (mode, sides) in [
            (Duplex::LongEdge, "sides=two-sided-long-edge"),
            (Duplex::ShortEdge, "sides=two-sided-short-edge"),
        ] {
            assert_eq!(
                super::pdf_args("2", "media=A4", mode, false, None),
                [
                    "-n",
                    "2",
                    "-o",
                    "media=A4",
                    "-o",
                    "ipp-attribute-fidelity=true",
                    "-o",
                    sides
                ]
            );
        }
        assert_eq!(
            super::pdf_args("1", "media=A4", Duplex::LongEdge, true, None),
            [
                "-n",
                "1",
                "-o",
                "media=A4",
                "-o",
                "sides=one-sided",
                "-o",
                "print-scaling=none"
            ]
        );
    }

    #[test]
    fn lost_lp_receipt_is_uncertain_even_without_a_job_number() {
        use super::*;
        use std::os::unix::process::ExitStatusExt;
        for (out, expected) in [("", None), ("request id is Label-A-72", Some("Label-A-72"))] {
            let output = std::process::Output {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: out.as_bytes().to_vec(),
                stderr: b"private /tmp/job.pdf".to_vec(),
            };
            let error = lp_receipt(
                output,
                "cups",
                &SubmitContext {
                    attempt_id: "a",
                    started: &|_| {},
                },
            )
            .unwrap_err();
            assert!(!error.to_string().contains("private"));
            assert!(
                matches!(error,PrintError::Uncertain{system_job_id,stage:"cups_receipt",..} if system_job_id.as_deref()==expected)
            );
        }
    }

    #[test]
    fn backend_names_follow_platform_variant() {
        assert_eq!(CupsPrintBackend::macos().backend_name(), "macos-cups");
        assert_eq!(
            CupsPrintBackend::macos().raw_backend_name(),
            "macos-cups-raw"
        );
        assert_eq!(CupsPrintBackend::linux().backend_name(), "linux-cups");
        assert_eq!(
            CupsPrintBackend::linux().raw_backend_name(),
            "linux-cups-raw"
        );
    }

    #[test]
    fn parses_lpstat_destinations_and_marks_default_printer() {
        let printers = parse_lpstat_destinations(
            "HP_LaserJet_Professional_M1136_MFP\nKONICA_MINOLTA_C364e\n",
            Some("HP_LaserJet_Professional_M1136_MFP"),
            &HashMap::from([(
                "HP_LaserJet_Professional_M1136_MFP".to_string(),
                "usb://HP/LaserJet".to_string(),
            )]),
        );

        assert_eq!(printers.len(), 2);
        assert_eq!(printers[0].name, "HP_LaserJet_Professional_M1136_MFP");
        assert!(printers[0].is_default);
        assert_eq!(printers[0].port.as_deref(), Some("usb://HP/LaserJet"));
        assert_eq!(printers[0].is_local, Some(true));
        assert_eq!(printers[0].is_network, Some(false));
        assert_eq!(printers[0].is_virtual, Some(false));
        assert_eq!(printers[1].name, "KONICA_MINOLTA_C364e");
        assert!(!printers[1].is_default);
    }

    #[test]
    fn parses_lpstat_devices() {
        let ports = parse_lpstat_devices(
            "device for Label_Printer: socket://192.168.1.20\ndevice for PDF: file:///tmp/output.pdf\n",
        );

        assert_eq!(
            ports.get("Label_Printer").map(String::as_str),
            Some("socket://192.168.1.20")
        );
        assert_eq!(
            ports.get("PDF").map(String::as_str),
            Some("file:///tmp/output.pdf")
        );
    }

    #[test]
    fn classifies_common_printer_ports() {
        assert_eq!(
            classify_port("usb://Zebra/ZD421"),
            (Some(true), Some(false), Some(false))
        );
        assert_eq!(
            classify_port("ipp://printer.local/ipp/print"),
            (Some(false), Some(true), Some(false))
        );
        assert_eq!(
            classify_port("file:///tmp/output.pdf"),
            (Some(false), Some(false), Some(true))
        );
    }

    #[test]
    fn parses_localized_default_destination() {
        assert_eq!(
            parse_default_destination("系统默认目的位置：HP_LaserJet_Professional_M1136_MFP\n")
                .as_deref(),
            Some("HP_LaserJet_Professional_M1136_MFP")
        );
    }

    #[test]
    fn parses_english_default_destination() {
        assert_eq!(
            parse_default_destination(
                "system default destination: HP_LaserJet_Professional_M1136_MFP\n"
            )
            .as_deref(),
            Some("HP_LaserJet_Professional_M1136_MFP")
        );
    }

    #[test]
    fn parses_lp_job_id_from_submission_output() {
        assert_eq!(
            parse_lp_job_id("request id is HP_LaserJet-42 (1 file(s))\n").as_deref(),
            Some("HP_LaserJet-42")
        );
        assert_eq!(
            parse_lp_job_id("request id is label-printer-123.\n").as_deref(),
            Some("label-printer-123")
        );
        assert_eq!(
            parse_lp_job_id("warning cups-2 token\nrequest id is label-printer-123.\n").as_deref(),
            Some("label-printer-123")
        );
        assert_eq!(parse_lp_job_id("lp output without id"), None);
    }

    #[test]
    fn parses_named_standard_papers_from_cups_options() {
        let papers = parse_lpoptions_papers(
            "PageSize/Page Size: *Letter A4 iso_a5_148x210mm na_legal_8.5x14in\n",
        );

        assert_paper(&papers, "Letter", 215.9, 279.4);
        assert_paper(&papers, "A4", 210.0, 297.0);
        assert_paper(&papers, "A5", 148.0, 210.0);
        assert_paper(&papers, "Legal", 215.9, 355.6);
    }

    #[test]
    fn parses_inches_and_millimeters_from_cups_size_tokens() {
        let papers = parse_lpoptions_papers(
            "PageSize/Page Size: *8.5x11 12x18 Custom.60x40mm iso_a4_210x297mm\n",
        );

        assert_paper(&papers, "215.9 x 279.4 mm", 215.9, 279.4);
        assert_paper(&papers, "304.8 x 457.2 mm", 304.8, 457.2);
        assert_paper(&papers, "60 x 40 mm", 60.0, 40.0);
        assert_paper(&papers, "A4", 210.0, 297.0);
    }

    #[test]
    fn parses_konica_jis_page_size_tokens() {
        let papers = parse_lpoptions_papers(
            "PageSize/Paper Size: A3JIS *A4JIS A5JIS A6JIS B4JIS B5JIS B6JIS 220mmx330mm 8.5x11 A4Wide\n",
        );

        assert_paper(&papers, "A3", 297.0, 420.0);
        assert_paper(&papers, "A4", 210.0, 297.0);
        assert_paper(&papers, "A5", 148.0, 210.0);
        assert_paper(&papers, "A6", 105.0, 148.0);
        assert_paper(&papers, "B4", 257.0, 364.0);
        assert_paper(&papers, "B5", 182.0, 257.0);
        assert_paper(&papers, "B6", 128.0, 182.0);
        assert_paper(&papers, "220 x 330 mm", 220.0, 330.0);
        assert_paper(&papers, "215.9 x 279.4 mm", 215.9, 279.4);
    }

    #[test]
    fn parses_trays_media_types_and_dpi_from_cups_options() {
        let output = "\
InputSlot/Media Source: *Auto Tray1/Tray_1 Manual/Manual_Feed
MediaType/Media Type: *Stationery Labels/Labels
Resolution/Output Resolution: *203dpi 300x300dpi 600dpi
";

        let trays = parse_lpoptions_trays(output);
        assert_eq!(trays[0].id, "Auto");
        assert_eq!(trays[1].name, "Tray 1");
        assert_eq!(trays[2].name, "Manual Feed");

        let media_types = parse_lpoptions_media_types(output);
        assert_eq!(media_types[0].id, "Stationery");
        assert_eq!(media_types[1].name, "Labels");

        assert_eq!(parse_lpoptions_dpi(output), Some(600));
    }

    fn assert_paper(papers: &[super::PaperInfo], name: &str, width_mm: f64, height_mm: f64) {
        let paper = papers
            .iter()
            .find(|paper| paper.name == name)
            .unwrap_or_else(|| panic!("missing paper {name} in {papers:?}"));

        assert_close(paper.width_mm, width_mm);
        assert_close(paper.height_mm, height_mm);
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 0.01,
            "expected {expected}, got {actual}"
        );
    }
}
