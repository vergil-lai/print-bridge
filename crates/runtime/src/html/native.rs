use super::{
    proxy::FilteringProxy, resource_policy::ResourcePolicy, EffectivePaper, HtmlRenderError,
    HtmlRenderFuture, HtmlRenderRequest, HtmlRenderResult, HtmlSource,
};
use cssparser::{Delimiter, ParseErrorKind, Parser, ParserInput, Token};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::LazyLock, time::Duration};
use turbo_html2pdf_core::{
    emit_pdf_with_images,
    html_layout::{layout_html_tree_in_viewport, HtmlOptions},
    image, paginate_with_geometry, svg,
    turbo_dom::rtdom::{serialize::serialize_outer, Tree},
    Diagnostics, EmitOptions, FontFace, FontRegistry, Fragment, FragmentContent, ImageCtx,
    ImageResolver, LintCode, PageGeometry,
};

static FONTS: LazyLock<FontRegistry> = LazyLock::new(|| {
    let mut fonts = FontRegistry::new();
    let sans = &[
        "sans-serif",
        "Microsoft YaHei",
        "微软雅黑",
        "SimHei",
        "黑体",
        "PingFang SC",
        "苹方",
    ];
    let serif = &["serif", "SimSun", "宋体"];
    for (bytes, family, weight, aliases) in [
        (
            include_bytes!("../../assets/fonts/NotoSansSC-Regular.otf").as_slice(),
            "Noto Sans SC",
            400,
            sans.as_slice(),
        ),
        (
            include_bytes!("../../assets/fonts/NotoSansSC-Bold.otf").as_slice(),
            "Noto Sans SC",
            700,
            sans.as_slice(),
        ),
        (
            include_bytes!("../../assets/fonts/NotoSerifSC-Regular.otf").as_slice(),
            "Noto Serif SC",
            400,
            serif.as_slice(),
        ),
    ] {
        let face = FontFace::from_bytes(bytes.to_vec(), family, weight, false)
            .expect("embedded Noto font");
        for alias in aliases {
            fonts.add(face.with_family(*alias));
        }
        fonts.add(face);
    }
    fonts
});

/// 在阻塞线程上完成排版，避免占用异步队列线程。
pub(super) fn render(request: HtmlRenderRequest) -> HtmlRenderFuture {
    Box::pin(async move {
        let html = match request.source {
            HtmlSource::Inline(html) => html,
            HtmlSource::Url(url) => {
                download_html(url, request.allowed_loopback_origin, &request.limits).await?
            }
        };
        let output_path = request.output_path;
        let pdf = tokio::task::spawn_blocking(move || to_pdf(html, request.paper))
            .await
            .map_err(HtmlRenderError::pdf_export)??;
        tokio::fs::write(&output_path, pdf)
            .await
            .map_err(HtmlRenderError::pdf_export)?;
        Ok(HtmlRenderResult {
            renderer: "turbo-html2pdf",
            output_path,
        })
    })
}

/// 仅通过过滤代理获取主文档，重定向也必须逐跳通过地址策略。
async fn download_html(
    url: url::Url,
    allowed_origin: Option<url::Url>,
    limits: &crate::config::LimitsConfig,
) -> Result<String, HtmlRenderError> {
    let mut proxy = FilteringProxy::start(ResourcePolicy::system(), None, allowed_origin).await?;
    let mut response = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(proxy.proxy_url().as_str())?)
        .timeout(Duration::from_secs(limits.download_timeout_seconds))
        .referer(false)
        .build()?
        .get(url)
        .send()
        .await?
        .error_for_status()?;
    if !response.status().is_success() {
        return Err(HtmlRenderError::Unsupported(
            "HTML download did not return a document",
        ));
    }
    let max_bytes = limits.max_file_size_mb.saturating_mul(1024 * 1024);
    if response.content_length().is_some_and(|len| len > max_bytes) {
        return Err(HtmlRenderError::Unsupported("HTML document too large"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) as u64 > max_bytes {
            return Err(HtmlRenderError::Unsupported("HTML document too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    proxy.shutdown().await;
    let html = String::from_utf8(bytes)
        .map_err(|_| HtmlRenderError::Unsupported("native HTML requires UTF-8"))?;
    if html.trim().is_empty() {
        return Err(HtmlRenderError::Unsupported("empty HTML document"));
    }
    Ok(html)
}

/// 直接排版原始 HTML，绕过模板执行，按任务纸张尺寸进行零页边距分页。
fn to_pdf(html: String, paper: EffectivePaper) -> Result<Vec<u8>, HtmlRenderError> {
    let (tree, images) = prepare(&html)?;
    let mut diagnostics = Diagnostics::default();
    let px = |mm: f64| (mm * 96.0 / 25.4) as f32;
    let geometry = PageGeometry {
        width: px(paper.width_mm),
        height: px(paper.height_mm),
        margin: Default::default(),
        ..PageGeometry::a4()
    };
    let context = ImageCtx {
        resolver: &images,
        body_height: Some(geometry.height),
    };
    let root = layout_html_tree_in_viewport(
        &tree,
        "",
        (geometry.width, geometry.height),
        &FONTS,
        &context,
        &HtmlOptions::default(),
        &mut diagnostics,
    );
    let pages = paginate_with_geometry(&root, geometry, &mut diagnostics);
    if diagnostics
        .lints
        .iter()
        .any(|lint| lint.code == LintCode::RegionOverflow)
    {
        return Err(HtmlRenderError::Unsupported(
            "native HTML content exceeds the page",
        ));
    }
    if missing_glyph(&root) {
        return Err(HtmlRenderError::Unsupported(
            "native HTML contains unsupported glyphs",
        ));
    }
    Ok(emit_pdf_with_images(
        &pages,
        &EmitOptions::default(),
        &images,
    ))
}

/// 内联图片占位符也会触发 NotdefGlyph，只检查真正绘制的字形。
fn missing_glyph(fragment: &Fragment) -> bool {
    if let FragmentContent::TextLine { glyphs, .. } = &fragment.content {
        return glyphs.iter().any(|glyph| glyph.glyph_id == 0);
    }
    fragment.children.iter().any(missing_glyph)
}

#[derive(Default)]
struct Images {
    data: HashMap<String, Vec<u8>>,
    pixels: u64,
}

const MAX_IMAGE_PIXELS: u64 = 16_000_000;
const MAX_JOB_PIXELS: u64 = 32_000_000;

impl ImageResolver for Images {
    /// 布局和 PDF 嵌入只读取本次任务提供的图片。
    fn resolve(&self, name: &str) -> Option<&[u8]> {
        self.data.get(name).map(Vec::as_slice)
    }
}

const INVALID_IMAGE: HtmlRenderError =
    HtmlRenderError::Unsupported("native HTML requires valid embedded PNG, JPEG or SVG images");
const INVALID_CSS: HtmlRenderError =
    HtmlRenderError::Unsupported("native HTML requires self-contained CSS");
const UNSUPPORTED_MEDIA: HtmlRenderError =
    HtmlRenderError::Unsupported("unsupported print media query, use renderer=browser");
const SVG_TEXT: HtmlRenderError =
    HtmlRenderError::Unsupported("SVG text requires renderer=browser");
const IMAGE_LIMIT: HtmlRenderError =
    HtmlRenderError::Unsupported("native HTML image pixel limit exceeded");

/// 底层固定按屏幕匹配媒体类型，在排版前选择打印样式。
fn matches_print(input: &mut Parser<'_, '_>) -> Result<bool, HtmlRenderError> {
    if input.is_exhausted() {
        return Ok(true);
    }
    let mut applies = false;
    loop {
        let negated = input.try_parse(|p| p.expect_ident_matching("not")).is_ok();
        if !negated {
            let _ = input.try_parse(|p| p.expect_ident_matching("only"));
        }
        let kind = input.expect_ident().map_err(|_| UNSUPPORTED_MEDIA)?;
        let print = kind.eq_ignore_ascii_case("print") || kind.eq_ignore_ascii_case("all");
        if !print && !kind.eq_ignore_ascii_case("screen") {
            return Err(UNSUPPORTED_MEDIA);
        }
        applies |= print != negated;
        if input.is_exhausted() {
            return Ok(applies);
        }
        input.expect_comma().map_err(|_| UNSUPPORTED_MEDIA)?;
    }
}

impl Images {
    /// 提前验证图片，渲染器默认会跳过无法解码的资源。
    fn add(&mut self, url: &str) -> Result<(), HtmlRenderError> {
        if self.data.contains_key(url) {
            return Ok(());
        }
        let data = image::decode_data_url(url).ok_or(INVALID_IMAGE)?;
        self.insert(url.to_owned(), data.bytes)
    }

    /// 在分配像素缓冲区前限制单张图片和整份文档的解码量。
    fn reserve_pixels(&mut self, width: u32, height: u32) -> Result<(), HtmlRenderError> {
        let pixels = u64::from(width) * u64::from(height);
        if pixels > MAX_IMAGE_PIXELS || self.pixels + pixels > MAX_JOB_PIXELS {
            return Err(IMAGE_LIMIT);
        }
        self.pixels += pixels;
        Ok(())
    }

    /// SVG 栅格化器没有字体，必须在文字变成空白图片前拒绝任务。
    fn insert(&mut self, name: String, bytes: Vec<u8>) -> Result<(), HtmlRenderError> {
        if svg::is_svg(&bytes) {
            let xml = std::str::from_utf8(&bytes).map_err(|_| INVALID_IMAGE)?;
            let doc = roxmltree::Document::parse(xml).map_err(|_| INVALID_IMAGE)?;
            for node in doc.descendants().filter(|n| n.is_element()) {
                match node.tag_name().name() {
                    "text" | "tspan" | "textPath" | "foreignObject" => return Err(SVG_TEXT),
                    "image" | "feImage" => {
                        for attr in node.attributes().filter(|a| a.name() == "href") {
                            if attr.value().starts_with('#') {
                                continue;
                            }
                            let nested =
                                image::decode_data_url(attr.value()).ok_or(INVALID_IMAGE)?;
                            if svg::is_svg(&nested.bytes) {
                                return Err(HtmlRenderError::Unsupported(
                                    "nested SVG images require renderer=browser",
                                ));
                            }
                            let size = image::probe(&nested.bytes).ok_or(INVALID_IMAGE)?;
                            self.reserve_pixels(size.width, size.height)?;
                        }
                    }
                    _ => {}
                }
            }
        }
        let size = image::probe(&bytes).ok_or(INVALID_IMAGE)?;
        self.reserve_pixels(size.width, size.height)?;
        image::decode(&bytes).ok_or(INVALID_IMAGE)?;
        self.data.insert(name, bytes);
        Ok(())
    }

    /// 按源码顺序移除非打印规则和已匹配的媒体外壳，保留其余 CSS 原文。
    fn print_css(&mut self, css: &str) -> Result<Option<String>, HtmlRenderError> {
        let mut removed = Vec::new();
        self.css(
            &mut Parser::new(&mut ParserInput::new(css)),
            0,
            &mut removed,
        )
        .map_err(|err| match err.kind {
            ParseErrorKind::Custom(reason) => reason,
            ParseErrorKind::Basic(_) => INVALID_CSS,
        })?;
        if removed.is_empty() {
            return Ok(None);
        }
        let mut result = String::new();
        let mut start = 0;
        for range in removed {
            result.push_str(&css[start..range.start]);
            result.push(' ');
            start = range.end;
        }
        result.push_str(&css[start..]);
        Ok(Some(result))
    }

    /// 解析媒体规则及资源，只校验打印时会使用的图片。
    fn css<'i>(
        &mut self,
        input: &mut Parser<'i, '_>,
        depth: u8,
        removed: &mut Vec<std::ops::Range<usize>>,
    ) -> Result<(), cssparser::ParseError<'i, HtmlRenderError>> {
        if depth > 64 {
            return Err(input.new_custom_error(INVALID_CSS));
        }
        while !input.is_exhausted() {
            if let Ok(url) = input.try_parse(Parser::expect_url) {
                self.add(&url).map_err(|err| input.new_custom_error(err))?;
                continue;
            }
            let start = input.position().byte_index();
            match input.next()? {
                Token::AtKeyword(name) if name.eq_ignore_ascii_case("media") => {
                    let applies = input
                        .parse_until_before(Delimiter::CurlyBracketBlock, |query| {
                            matches_print(query).map_err(|err| query.new_custom_error(err))
                        })?;
                    input.expect_curly_bracket_block()?;
                    let end = input.parse_nested_block(|inner| {
                        if !applies {
                            while inner.next().is_ok() {}
                            return Ok(start);
                        }
                        removed.push(start..inner.position().byte_index());
                        self.css(inner, depth + 1, removed)?;
                        Ok(inner.position().byte_index())
                    })?;
                    removed.push(end..input.position().byte_index());
                }
                Token::AtKeyword(name) if name.eq_ignore_ascii_case("import") => {
                    return Err(input.new_custom_error(INVALID_CSS))
                }
                Token::BadUrl(_) => return Err(input.new_custom_error(INVALID_CSS)),
                Token::Function(_)
                | Token::CurlyBracketBlock
                | Token::SquareBracketBlock
                | Token::ParenthesisBlock => {
                    input.parse_nested_block(|inner| self.css(inner, depth + 1, removed))?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// 拒绝依赖浏览器的内容，并把内联 SVG 作为图片交给原生渲染器。
fn prepare(html: &str) -> Result<(Tree, Images), HtmlRenderError> {
    let mut tree = Tree::parse(html);
    let mut images = Images::default();
    let mut nodes = vec![(tree.root(), 0)];
    while let Some((node, depth)) = nodes.pop() {
        if depth > 128 {
            return Err(HtmlRenderError::Unsupported("native HTML nesting too deep"));
        }
        nodes.extend(
            tree.children(node)
                .into_iter()
                .map(|child| (child, depth + 1)),
        );
        let Some(tag) = tree.local_name(node) else {
            continue;
        };
        if matches!(
            tag,
            "script"
                | "iframe"
                | "object"
                | "embed"
                | "canvas"
                | "link"
                | "video"
                | "audio"
                | "source"
        ) || tag.starts_with("t:")
            || tree.get_attribute(node, "srcset").is_some()
            || tree
                .attributes(node)
                .iter()
                .any(|(key, _)| key.starts_with("on"))
        {
            return Err(HtmlRenderError::Unsupported(
                "native HTML requires static, self-contained HTML",
            ));
        }
        if matches!(tag, "image" | "use")
            && ["href", "xlink:href"]
                .iter()
                .filter_map(|attr| tree.get_attribute(node, attr))
                .any(|url| !url.starts_with('#') && !url.starts_with("data:"))
        {
            return Err(INVALID_IMAGE);
        }
        if tag == "img" {
            images.add(tree.get_attribute(node, "src").ok_or(INVALID_IMAGE)?)?;
        }
        if tag == "style" {
            let media = tree.get_attribute(node, "media").unwrap_or_default();
            if !matches_print(&mut Parser::new(&mut ParserInput::new(media)))? {
                tree.set_text_content(node, "");
                continue;
            }
            tree.remove_attribute(node, "media");
            if let Some(css) = images.print_css(&tree.text_content(node))? {
                tree.set_text_content(node, &css);
            }
        }
        if let Some(css) = tree.get_attribute(node, "style") {
            if let Some(css) = images.print_css(css)? {
                tree.set_attribute(node, "style", &css);
            }
        }
    }
    let svgs = tree.query_selector_all("svg:not(svg svg)");
    for &svg in svgs.iter() {
        tree.set_attribute(svg, "xmlns", "http://www.w3.org/2000/svg");
        let bytes = serialize_outer(&tree, svg).into_bytes();
        let name = format!("inline-svg-{:x}", Sha256::digest(&bytes));
        if !images.data.contains_key(&name) {
            images.insert(name.clone(), bytes)?;
        }
        let img = tree.create_element("img");
        tree.set_attribute(img, "src", &name);
        for attr in ["id", "class", "width", "height", "style"] {
            if let Some(value) = tree.get_attribute(svg, attr).map(str::to_owned) {
                tree.set_attribute(img, attr, &value);
            }
        }
        if let Some(parent) = tree.parent(svg) {
            tree.insert_before(parent, img, Some(svg));
            tree.remove_child(parent, svg);
        }
    }
    Ok((tree, images))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html::default_html_renderer;

    #[tokio::test]
    async fn native_url_filters_redirects_and_limits_streamed_html() {
        use axum::{body::Body, response::Redirect, routing::get, Router};
        use tokio::net::TcpListener;
        let blocked = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = format!("http://{}/private", blocked.local_addr().unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin =
            url::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let app = Router::new()
            .route(
                "/redirect",
                get(move || async move { Redirect::temporary(&target) }),
            )
            .route(
                "/large",
                get(|| async {
                    Body::from_stream(futures_util::stream::iter([
                        Ok::<_, std::io::Error>(vec![b'x'; 1024 * 1024]),
                        Ok(vec![b'y']),
                    ]))
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut limits = crate::config::AgentConfig::default().limits;
        limits.max_file_size_mb = 1;
        let result = download_html(
            origin.join("redirect").unwrap(),
            Some(origin.clone()),
            &limits,
        )
        .await;
        assert!(
            matches!(result, Err(HtmlRenderError::Download(e)) if e.status() == Some(reqwest::StatusCode::FORBIDDEN))
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), blocked.accept())
                .await
                .is_err()
        );
        assert!(matches!(
            download_html(origin.join("large").unwrap(), Some(origin), &limits).await,
            Err(HtmlRenderError::Unsupported("HTML document too large"))
        ));
        server.abort();
    }

    #[tokio::test]
    async fn raw_html_renders_literal_text_and_images_on_job_paper_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let output_path = dir.path().join("label.pdf");
        let html = r#"<style>@page {size:A4;margin:20mm} body{font:14px '微软雅黑'}</style>
            <b>出库单</b> 中文 <span style="font-family:宋体">宋体</span> {{ 6 * 7 }}
            <img width="30" height="30" src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='24' height='24'%3E%3Crect width='24' height='24' fill='red'/%3E%3C/svg%3E">
            <svg width="20" height="20"><rect width="20" height="20" fill="blue"/></svg>"#;
        let request = HtmlRenderRequest {
            source: HtmlSource::Inline(html.into()),
            renderer: crate::protocol::HtmlRendererKind::Native,
            limits: crate::config::AgentConfig::default().limits,
            paper: EffectivePaper {
                width_mm: 100.0,
                height_mm: 50.0,
            },
            output_path: output_path.clone(),
            allowed_loopback_origin: None,
            wait_ms: 30000,
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            default_html_renderer().render(request),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.renderer, "turbo-html2pdf");
        assert_eq!(result.output_path, output_path);
        let bytes = std::fs::read(output_path).unwrap();
        let doc = lopdf::Document::load_mem(&bytes).unwrap();
        let pages = doc.get_pages();
        assert_eq!(pages.len(), 1);
        let page = pages[&1];
        let bounds = doc
            .get_dictionary(page)
            .unwrap()
            .get(b"MediaBox")
            .unwrap()
            .as_array()
            .unwrap();
        assert!((bounds[2].as_float().unwrap() - 100.0 * 72.0 / 25.4).abs() < 0.01);
        assert!((bounds[3].as_float().unwrap() - 50.0 * 72.0 / 25.4).abs() < 0.01);
        assert_eq!(doc.get_page_images(page).unwrap().len(), 2);
        let text = doc.extract_text(&[1]).unwrap();
        assert!(
            text.contains("出库单") && text.replace(' ', "").contains("{{6*7}}"),
            "{text:?}"
        );
    }

    #[test]
    fn paginates_chinese_table_and_embeds_data_images() {
        use ::image::{ImageFormat, RgbImage};
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let data = |format| {
            let mut bytes = std::io::Cursor::new(Vec::new());
            RgbImage::new(8, 8).write_to(&mut bytes, format).unwrap();
            STANDARD.encode(bytes.into_inner())
        };
        let png = data(ImageFormat::Png);
        let jpeg = data(ImageFormat::Jpeg);
        let mut html = format!(
            r#"<style>body{{margin:0}} td{{height:30px}} .logo{{width:24px;height:24px;background-image:url('data:image/png;base64,{png}')}}</style><div class="logo"></div><img src="data:image/jpeg;base64,{jpeg}"><table>"#
        );
        for i in 1..=100 {
            html.push_str(&format!("<tr><td>订单{i:03}</td></tr>"));
        }
        html.push_str("</table>");
        let bytes = to_pdf(
            html,
            EffectivePaper {
                width_mm: 210.0,
                height_mm: 297.0,
            },
        )
        .unwrap();
        let doc = lopdf::Document::load_mem(&bytes).unwrap();
        let pages = doc.get_pages();
        assert!(pages.len() > 1);
        assert_eq!(doc.get_page_images(pages[&1]).unwrap().len(), 2);
        let text = doc
            .extract_text(&pages.keys().copied().collect::<Vec<_>>())
            .unwrap();
        for i in 1..=100 {
            assert_eq!(text.matches(&format!("订单{i:03}")).count(), 1, "row {i}");
        }
    }

    #[test]
    fn rejects_svg_text_in_inline_img_and_css() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="40"><text y="20">订单 A123</text></svg>"#;
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let url = format!("data:image/svg+xml;base64,{}", STANDARD.encode(svg));
        for html in [
            svg.to_owned(),
            format!(r#"<img src="{url}">"#),
            format!("<style>p{{background:url('{url}')}}</style>"),
        ] {
            assert!(
                matches!(prepare(&html), Err(HtmlRenderError::Unsupported(reason)) if reason.contains("browser"))
            );
        }
    }

    #[test]
    fn prints_only_print_media_and_reuses_identical_inline_svg() {
        let svg = r#"<svg width="12" height="12"><rect width="8" height="8"/></svg>"#;
        let html = format!(
            r#"
            <style>@media print {{.screen {{display:none}}}} @media screen {{.paper {{display:none}}}}</style>
            <style media="print">.hidden {{display:none}}</style>
            <style media="screen">.visible {{display:none}}</style>
            <div class="screen">SCREEN</div><div class="paper">PRINT</div>
            <div class="hidden">HIDDEN</div><div class="visible">VISIBLE</div>
            {svg}{svg}"#
        );
        let bytes = to_pdf(
            html,
            EffectivePaper {
                width_mm: 100.0,
                height_mm: 50.0,
            },
        )
        .unwrap();
        let doc = lopdf::Document::load_mem(&bytes).unwrap();
        let text = doc.extract_text(&[1]).unwrap();
        assert!(text.contains("PRINT") && text.contains("VISIBLE"), "{text}");
        assert!(
            !text.contains("SCREEN") && !text.contains("HIDDEN"),
            "{text}"
        );
        assert_eq!(doc.get_page_images(doc.get_pages()[&1]).unwrap().len(), 1);
    }

    #[test]
    fn limits_decoded_pixels_before_allocating_images() {
        let mut images = Images::default();
        assert!(images.reserve_pixels(4000, 4001).is_err());
        assert!(images.reserve_pixels(u32::MAX, u32::MAX).is_err());
        images.reserve_pixels(4000, 4000).unwrap();
        images.reserve_pixels(4000, 4000).unwrap();
        assert!(images.reserve_pixels(1, 1).is_err());
        // SVG 按两倍尺寸栅格化，CSS 显示尺寸不能作为解码预算。
        assert!(matches!(
            prepare(r#"<svg width="2001" height="2000" style="width:10px;height:10px"></svg>"#),
            Err(HtmlRenderError::Unsupported(
                "native HTML image pixel limit exceeded"
            ))
        ));
        let (_, images) = prepare(r#"<svg width="10" height="10"></svg><svg width="10" height="10"></svg><svg width="20" height="10"></svg>"#).unwrap();
        assert_eq!(images.pixels, 20 * 20 + 40 * 20);
    }

    #[test]
    fn media_selection_preserves_order_and_rejects_unknown_conditions() {
        let mut images = Images::default();
        let css = r#"a{color:red}@media screen{b{background:url(outer.png)}}@media only print, screen{c{color:blue}@media not print{d{color:red}}}e{color:green}"#;
        let selected = images.print_css(css).unwrap().unwrap();
        assert_eq!(
            selected.replace(' ', ""),
            "a{color:red}c{color:blue}e{color:green}"
        );
        for html in [
            "<style>@media print and (color){p{display:none}}</style>",
            "<style media='(max-width:60em)'>p{display:none}</style>",
        ] {
            assert!(
                matches!(prepare(html), Err(HtmlRenderError::Unsupported(reason)) if reason.contains("browser"))
            );
        }
    }

    #[test]
    fn rejects_dynamic_and_external_resources() {
        for html in [
            "<ScRiPt>alert(1)</ScRiPt>",
            "<div onclick='x()'></div>",
            "<link rel=stylesheet href='https://example.org/a.css'>",
            "<svg><image href='https://example.org/logo.png'/></svg>",
            "<img src='https://example.org/logo.png'>",
            "<img src='data:image/png;base64,invalid'>",
            "<style>@import 'a.css';</style>",
            "<style>.a{background:url(//example.org/a.png)}</style>",
            "<div style=\"background:url('file:///logo.png')\"></div>",
        ] {
            assert!(prepare(html).is_err(), "{html}");
        }
    }
}
