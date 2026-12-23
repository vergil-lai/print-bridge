pub mod browser;
mod native;

pub mod resource_policy;

pub mod proxy;

use crate::{
    config::LimitsConfig,
    protocol::{EffectivePaper, RendererKind},
};
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};
use thiserror::Error;
use url::Url;

/// HTML 作业的页面来源。
#[derive(Debug, Clone)]
pub enum HtmlSource {
    Url(Url),
    Inline(String),
}

/// HTML 渲染输入，等待时间仅用于浏览器引擎。
#[derive(Debug, Clone)]
pub struct HtmlRenderRequest {
    pub source: HtmlSource,
    pub renderer: RendererKind,
    pub limits: LimitsConfig,
    /// 允许访问的、与提交页面同源的本机 HTML 地址。
    pub allowed_loopback_origin: Option<Url>,
    pub paper: EffectivePaper,
    pub wait_ms: u64,
    pub output_path: PathBuf,
}

/// HTML 渲染成功后的 PDF 结果。
#[derive(Debug, Clone)]
pub struct HtmlRenderResult {
    pub renderer: &'static str,
    pub output_path: PathBuf,
}

/// HTML 渲染的异步结果。
pub type HtmlRenderFuture =
    Pin<Box<dyn Future<Output = Result<HtmlRenderResult, HtmlRenderError>> + Send>>;

/// 将受限 HTML 来源渲染为 PDF 的后端。
pub trait HtmlRenderer: Send + Sync {
    fn render(&self, request: HtmlRenderRequest) -> HtmlRenderFuture;
}

struct DefaultHtmlRenderer;

/// 为桌面端和服务端提供相同的 HTML 分流策略。
pub(crate) fn default_html_renderer() -> Arc<dyn HtmlRenderer> {
    Arc::new(DefaultHtmlRenderer)
}

impl HtmlRenderer for DefaultHtmlRenderer {
    /// 按任务选择渲染器，不根据来源或失败结果切换。
    fn render(&self, request: HtmlRenderRequest) -> HtmlRenderFuture {
        match request.renderer {
            RendererKind::Browser => {
                browser::BrowserHtmlRenderer::new(resource_policy::ResourcePolicy::system())
                    .render(request)
            }
            RendererKind::Native => native::render(request),
            RendererKind::System => Box::pin(async {
                Err(HtmlRenderError::pdf_export(
                    "system renderer is only available for Office",
                ))
            }),
        }
    }
}

/// HTML 渲染阶段发生的错误。
#[derive(Debug, Error)]
pub enum HtmlRenderError {
    #[error("no installed Chromium-family browser is available; searched: {searched:?}")]
    RendererUnavailable { searched: Vec<String> },
    #[error("blocked HTML resource: {resource}")]
    BlockedResource { resource: String },
    #[error("HTML document download failed")]
    Download(#[from] reqwest::Error),
    #[error("browser navigation failed: {message}")]
    Navigation { message: String },
    #[error("browser rendering timed out after {timeout_ms}ms")]
    Timeout { timeout_ms: u64 },
    #[error("unsupported native HTML content: {0}")]
    Unsupported(&'static str),
    #[error("HTML PDF export failed: {message}")]
    PdfExport { message: String },
    #[error("invalid proxy request: {reason}")]
    InvalidProxyRequest { reason: String },
    #[error("HTML proxy I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("HTML proxy HTTP error: {0}")]
    Http(#[from] hyper::Error),
}

impl HtmlRenderError {
    /// 统一封装浏览器与原生 PDF 导出错误。
    fn pdf_export(error: impl std::fmt::Display) -> Self {
        Self::PdfExport {
            message: error.to_string(),
        }
    }
}
