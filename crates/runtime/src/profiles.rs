use crate::{
    printing::{PrintError, PrintOptions},
    protocol::{ErrorCode, PrintJobInput, SupportedFormat},
    state::AgentState,
};
use print_bridge_core::{
    config::PrintingConfig,
    profiles::{valid_id, PrintProfile, ProfileInfo},
};
use std::{collections::HashMap, time::Duration};
use tokio::time::timeout;

/// 固定选择的打印机兼容模式，防止排队期间被后续配置修改。
pub fn snapshot(p: &PrintProfile, _config: &PrintingConfig) -> PrintProfile {
    #[cfg(windows)]
    {
        use print_bridge_core::{printing::RenderMode, profiles::Compatibility};
        let mut p = p.clone();
        if p.compatibility == Compatibility::Default {
            p.compatibility = match _config.render_mode(&p.printer_name) {
                RenderMode::Hdc => Compatibility::Hdc,
                RenderMode::Bitmap => Compatibility::Bitmap,
            };
        }
        p
    }
    #[cfg(not(windows))]
    p.clone()
}

/// 方案和校准测试使用相同的纸张与驱动选项。
pub fn options(p: &PrintProfile, copies: u16) -> PrintOptions {
    PrintOptions {
        printer_name: p.printer_name.clone(),
        paper: crate::queue::paper_info_from_effective(&p.effective_paper()),
        copies,
        duplex: p.duplex,
        color_mode: p.color_mode,
        profile: Some(Box::new(p.clone())),
        alignment_test: false,
        #[cfg(windows)]
        render_mode: if p.compatibility == print_bridge_core::profiles::Compatibility::Bitmap {
            print_bridge_core::printing::RenderMode::Bitmap
        } else {
            print_bridge_core::printing::RenderMode::Hdc
        },
    }
}

/// Windows 队列名称与系统打印后端一样忽略大小写。
fn queue_key(name: &str) -> String {
    if cfg!(windows) {
        name.to_lowercase()
    } else {
        name.to_owned()
    }
}

/// 读取队列名称，枚举失败与空设备列表分开处理。
async fn printers(state: &AgentState) -> Result<HashMap<String, String>, ErrorCode> {
    let backend = state.printing.clone();
    let names = timeout(Duration::from_secs(3), async move {
        match backend.profile_queues().await {
            Err(PrintError::UnsupportedPlatform) => {
                tokio::task::spawn_blocking(move || backend.list_printers())
                    .await
                    .map_err(|_| PrintError::UnsupportedPlatform)?
            }
            result => result,
        }
    })
    .await
    .map_err(|_| ErrorCode::PrintFailed)?
    .map_err(|_| ErrorCode::PrintFailed)?;
    Ok(names
        .into_iter()
        .map(|p| (queue_key(&p.name), p.name))
        .collect())
}

/// 绑定状态不依赖打印机当前是否有纸或是否在线。
async fn check(
    state: &AgentState,
    printers: &HashMap<String, String>,
    p: &PrintProfile,
    raw: bool,
) -> Result<(), ErrorCode> {
    let name = printers
        .get(&queue_key(&p.printer_name))
        .ok_or(ErrorCode::PrinterNotFound)?;
    if raw {
        return Ok(());
    }
    let mut opts = options(p, 1);
    opts.printer_name.clone_from(name);
    let _slot = state
        .duplex_slots
        .acquire()
        .await
        .map_err(|_| ErrorCode::PrintFailed)?;
    timeout(Duration::from_secs(3), state.printing.check_profile(opts))
        .await
        .map_err(|_| ErrorCode::PrintFailed)?
        .map_err(error_code)
}

/// 将设备检查结果转成可公开的协议错误码。
pub(crate) fn error_code(e: PrintError) -> ErrorCode {
    match e {
        PrintError::PrinterNotFound(_) => ErrorCode::PrinterNotFound,
        PrintError::PaperNotFound(_) => ErrorCode::PaperNotFound,
        PrintError::ColorModeNotSupported => ErrorCode::ColorModeNotSupported,
        PrintError::DuplexNotSupported => ErrorCode::DuplexNotSupported,
        _ => ErrorCode::PrintFailed,
    }
}

/// 只向外暴露标识、名称与可用状态。限制慢驱动并行度，保持配置顺序。
pub async fn inspect(
    state: &AgentState,
    profiles: &[PrintProfile],
) -> Result<Vec<ProfileInfo>, ErrorCode> {
    if profiles.is_empty() {
        return Ok(vec![]);
    }
    let names = printers(state).await?;
    let mut infos = Vec::with_capacity(profiles.len());
    for chunk in profiles.chunks(6) {
        let results =
            futures_util::future::join_all(chunk.iter().map(|p| check(state, &names, p, false)))
                .await;
        for (p, result) in chunk.iter().zip(results) {
            infos.push(ProfileInfo {
                id: p.id.clone(),
                name: p.name.clone(),
                available: result.is_ok(),
                error_code: result.err(),
            });
        }
    }
    Ok(infos)
}

/// 对同一请求只读一次配置，先解析整个批次再允许入队。
pub async fn prepare(state: &AgentState, jobs: &mut [PrintJobInput]) -> Result<(), ErrorCode> {
    let config = {
        let current = state.config.read().await;
        if jobs.len() > current.limits.max_batch_jobs {
            return Err(ErrorCode::BatchTooLarge);
        }
        if jobs.iter().any(|job| {
            job.format != SupportedFormat::Raw
                && job
                    .copies
                    .is_some_and(|n| n == 0 || n > current.limits.max_copies)
        }) {
            return Err(ErrorCode::CopiesOutOfRange);
        }
        if !jobs.iter().any(|j| j.profile.is_some()) {
            return Ok(());
        }
        current.printing.clone()
    };
    let mut checks = HashMap::new();
    for job in jobs.iter_mut() {
        let Some(id) = &job.profile else { continue };
        if !valid_id(id) {
            return Err(ErrorCode::InvalidProfile);
        }
        let p = config
            .profiles
            .iter()
            .find(|p| p.id.eq_ignore_ascii_case(id))
            .ok_or(ErrorCode::ProfileNotFound)?;
        let raw = job.format == SupportedFormat::Raw;
        checks.insert((&p.id, raw), p);
        if !raw {
            job.paper = Some(p.effective_paper());
            job.color_mode = Some(p.color_mode);
            job.duplex = Some(p.duplex);
        }
        job.resolved_profile = Some(Box::new(snapshot(p, &config)));
    }
    let names = printers(state).await?;
    futures_util::future::try_join_all(
        checks
            .into_iter()
            .map(|((_, raw), p)| check(state, &names, p, raw)),
    )
    .await?;
    for job in jobs {
        if let Some(p) = &mut job.resolved_profile {
            p.printer_name
                .clone_from(&names[&queue_key(&p.printer_name)]);
            job.printer_name = Some(p.printer_name.clone());
        }
    }
    Ok(())
}
